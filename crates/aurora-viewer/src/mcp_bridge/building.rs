//! Phase 5 (C5) MCP building, scripting, and material handlers:
//! `prim_duplicate`, `prim_select`, `linkset_transform`, `build_transaction`,
//! `script_reset`, `script_set_running`, `prim_set_gltf_material`,
//! `prim_set_media`, and `prim_set_sculpt`.

use super::*;
use crate::build::materials::GltfUpdate;
use aurora_assets::material::{AlphaMode, PbrOverride, TextureTransform};
use aurora_net::RegionHandle;
use aurora_net::build::{BuildCmd, TransformUpdate};
use aurora_prim::extra::{
    FlexibleParams, LightParams, PARAMS_FLEXIBLE, PARAMS_LIGHT, PARAMS_SCULPT, pack_flexible, pack_light, pack_sculpt,
};
use aurora_prim::params::{LL_PCODE_PATH_FLEXIBLE, LL_PCODE_PATH_LINE, LL_SCULPT_FLAG_INVERT, LL_SCULPT_FLAG_MIRROR, SculptParams};

pub(super) struct PendingDuplicate {
    region: RegionHandle,
    known_ids: HashSet<u32>,
    expected_positions: Vec<Vec3>,
    probed_uuids: HashSet<Uuid>,
    confirmed: Vec<(u32, Uuid, [f32; 3])>,
    expected_count: usize,
    last_polled: Option<Instant>,
    started: Instant,
    deadline: Duration,
    pub(super) reply_tx: oneshot::Sender<Result<ViewerResponse, McpError>>,
}

pub(super) struct PendingMediaEdit {
    handle: RegionHandle,
    local_id: u32,
    object_uuid: Uuid,
    face: u8,
    clear: bool,
    spec: Value,
    started: Instant,
    deadline: Duration,
    pub(super) reply_tx: oneshot::Sender<Result<ViewerResponse, McpError>>,
}

#[derive(Debug, Clone)]
pub(super) struct GroupTransformTarget {
    pub local_id: u32,
    pub is_root: bool,
    /// Parent root `local_id` when linked (`0` for standalone/root prims).
    pub parent_local_id: u32,
    /// Region-space pose of the parent root when `parent_local_id != 0`.
    pub parent_world_pos: Vec3,
    pub parent_world_rot: Quat,
    /// Stored prim transform (`o.position`/`o.rotation`/`o.scale`): region-space for roots, root-relative for children.
    pub position: Vec3,
    pub rotation: Quat,
    pub scale: Vec3,
}

#[derive(Debug, Clone)]
struct PrimSnapshot {
    idx: usize,
    local_id: u32,
    object_uuid: Uuid,
    position: Vec3,
    rotation: Quat,
    scale: Vec3,
    volume: aurora_prim::VolumeParams,
    te: Option<Arc<aurora_prim::TextureEntry>>,
    media_url: String,
    gltf_asset: Option<Vec<(u8, Uuid)>>,
    gltf_overrides: Option<Arc<[(u8, PbrOverride)]>>,
    physics_flags: u32,
    physics_params: Option<aurora_net::build::PhysicsParams>,
    name: Option<String>,
    description: Option<String>,
    media_data: Option<crate::media::entry::ObjectMediaData>,
    legacy_faces: Vec<(u8, Uuid, Option<crate::scene::legacy_mat::LegacyMaterial>)>,
    was_animated_mesh: bool,
    num_faces: usize,
    touched_te: bool,
    touched_metadata: bool,
    touched_physics_params: bool,
    touched_animated_mesh: bool,
    touched_media: bool,
    touched_gltf: bool,
    touched_legacy: bool,
    touched_legacy_faces: Vec<u8>,
    /// True when a root transform moved the entire linkset (`linked: true`).
    linked_root_moved: bool,
    /// True when a root transform also ran with `root_only: true` (`linked: false`).
    root_only_moved: bool,
    /// Pre-transaction poses `(local_id, idx, pos, rot, scale)` of linked children
    /// when a root prim is transformed in a transaction.
    linked_children: Vec<(u32, usize, Vec3, Quat, Vec3)>,
}

/// Pure helper computing batched [`TransformUpdate`]s for a linkset/group
/// (`translate`, `rotate_deg` around `pivot`, and `scale_factor` clamped to `[0.01, 64.0]`).
///
/// Linked children (`parent_local_id != 0`) are resolved into region space before
/// applying the group transform, then converted back into the transformed root's
/// local frame as required by [`TransformUpdate`].
pub(super) fn compute_group_transforms(
    targets: &[GroupTransformTarget],
    translate: Option<[f32; 3]>,
    rotate_deg: Option<[f32; 3]>,
    pivot: Option<[f32; 3]>,
    scale_factor: Option<[f32; 3]>,
) -> Vec<(TransformUpdate, Vec3, Quat, Vec3)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let world_poses: Vec<(Vec3, Quat)> = targets
        .iter()
        .map(|t| {
            if t.parent_local_id == 0 {
                (t.position, t.rotation)
            } else {
                (
                    t.parent_world_pos + t.parent_world_rot * t.position,
                    (t.parent_world_rot * t.rotation).normalize(),
                )
            }
        })
        .collect();
    let default_pivot = targets
        .iter()
        .enumerate()
        .find(|(_, t)| t.is_root)
        .map(|(i, _)| world_poses[i].0)
        .unwrap_or_else(|| {
            let sum: Vec3 = world_poses.iter().map(|(p, _)| *p).sum();
            sum / targets.len() as f32
        });
    let pivot_v = pivot.map(Vec3::from_array).unwrap_or(default_pivot);
    let trans_v = translate.map(Vec3::from_array).unwrap_or(Vec3::ZERO);
    let delta_rot = rotate_deg
        .map(|r| Quat::from_euler(EulerRot::XYZ, r[0].to_radians(), r[1].to_radians(), r[2].to_radians()))
        .unwrap_or(Quat::IDENTITY);
    let scale_f = scale_factor.map(Vec3::from_array).unwrap_or(Vec3::ONE);
    let has_scale = scale_factor.is_some();

    let clamp_scale = |s: Vec3| Vec3::new(s.x.clamp(0.01, 64.0), s.y.clamp(0.01, 64.0), s.z.clamp(0.01, 64.0));

    let mut transformed_world: Vec<(Vec3, Quat, Vec3)> = Vec::with_capacity(targets.len());
    let mut transformed_roots: HashMap<u32, (Vec3, Quat)> = HashMap::new();
    for (t, (wpos, wrot)) in targets.iter().zip(world_poses.iter()) {
        let rel = *wpos - pivot_v;
        let scaled_rel = if has_scale { rel * scale_f } else { rel };
        let new_wpos = pivot_v + delta_rot * scaled_rel + trans_v;
        let new_wrot = (delta_rot * *wrot).normalize();
        let new_scale = if has_scale { clamp_scale(t.scale * scale_f) } else { t.scale };
        if t.parent_local_id == 0 {
            transformed_roots.insert(t.local_id, (new_wpos, new_wrot));
        }
        transformed_world.push((new_wpos, new_wrot, new_scale));
    }

    targets
        .iter()
        .zip(transformed_world)
        .map(|(t, (new_wpos, new_wrot, new_scale))| {
            let (out_pos, out_rot) = if t.parent_local_id == 0 {
                (new_wpos, new_wrot)
            } else {
                let (ppos, prot) = transformed_roots
                    .get(&t.parent_local_id)
                    .copied()
                    .unwrap_or((t.parent_world_pos, t.parent_world_rot));
                let inv = prot.inverse();
                (inv * (new_wpos - ppos), (inv * new_wrot).normalize())
            };
            (
                TransformUpdate {
                    local_id: t.local_id,
                    position: Some(out_pos),
                    rotation: Some(out_rot),
                    scale: has_scale.then_some(new_scale),
                    linked: false,
                    uniform: false,
                },
                out_pos,
                out_rot,
                new_scale,
            )
        })
        .collect()
}

fn parse_alpha_mode(s: &str) -> Result<AlphaMode, McpError> {
    match s.trim().to_ascii_lowercase().as_str() {
        "opaque" => Ok(AlphaMode::Opaque),
        "blend" => Ok(AlphaMode::Blend),
        "mask" => Ok(AlphaMode::Mask),
        other => Err(McpError::InvalidParams(format!(
            "unknown alpha_mode '{other}'; expected opaque|blend|mask"
        ))),
    }
}

fn parse_uuid_value(v: &Value, field: &str) -> Result<Uuid, McpError> {
    let s = v
        .as_str()
        .map(str::trim)
        .ok_or_else(|| McpError::InvalidParams(format!("'{field}' must be a UUID string")))?;
    Uuid::parse_str(s).map_err(|e| McpError::InvalidParams(format!("invalid UUID for '{field}': {e}")))
}

fn parse_finite_f32(v: &Value, key: &str, index: usize) -> Result<f32, McpError> {
    let n = v
        .as_f64()
        .ok_or_else(|| McpError::InvalidParams(format!("'{key}[{index}]' must be a finite number")))?;
    let f = n as f32;
    if !f.is_finite() {
        return Err(McpError::InvalidParams(format!("'{key}[{index}]' must be a finite f32 value")));
    }
    Ok(f)
}

fn json_f32_3(v: Option<&Value>, key: &str) -> Result<Option<[f32; 3]>, McpError> {
    let Some(val) = v else { return Ok(None) };
    let arr = val
        .as_array()
        .ok_or_else(|| McpError::InvalidParams(format!("'{key}' must be [x, y, z]")))?;
    if arr.len() != 3 {
        return Err(McpError::InvalidParams(format!("'{key}' must have 3 numbers")));
    }
    Ok(Some([
        parse_finite_f32(&arr[0], key, 0)?,
        parse_finite_f32(&arr[1], key, 1)?,
        parse_finite_f32(&arr[2], key, 2)?,
    ]))
}

fn json_f32_4(v: Option<&Value>, key: &str) -> Result<Option<[f32; 4]>, McpError> {
    let Some(val) = v else { return Ok(None) };
    let arr = val
        .as_array()
        .ok_or_else(|| McpError::InvalidParams(format!("'{key}' must be [x, y, z, w]")))?;
    if arr.len() != 4 {
        return Err(McpError::InvalidParams(format!("'{key}' must have 4 numbers")));
    }
    Ok(Some([
        parse_finite_f32(&arr[0], key, 0)?,
        parse_finite_f32(&arr[1], key, 1)?,
        parse_finite_f32(&arr[2], key, 2)?,
        parse_finite_f32(&arr[3], key, 3)?,
    ]))
}

impl App {
    pub(super) fn start_mcp_prim_duplicate(
        &mut self,
        local_ids: Vec<u32>,
        offset: [f32; 3],
        select_copy: bool,
        timeout_ms: u64,
        reply_tx: oneshot::Sender<Result<ViewerResponse, McpError>>,
    ) {
        let Some(handle) = self.world.main_region else {
            let _ = reply_tx.send(Err(McpError::NotInWorld));
            return;
        };
        if !self.world.rlva_can_build() {
            let _ = reply_tx.send(Err(McpError::PermissionDenied("RLVa prevents building here".into())));
            return;
        }
        let mut expected_positions = Vec::with_capacity(local_ids.len());
        let off_v = Vec3::from_array(offset);
        for &lid in &local_ids {
            let idx = match self.resolve_prim_by_local_id(lid) {
                Ok((i, _)) => i,
                Err(e) => {
                    let _ = reply_tx.send(Err(e));
                    return;
                }
            };
            if let Err(e) = self.check_object_modify_permission(idx) {
                let _ = reply_tx.send(Err(e));
                return;
            }
            if let Some(obj) = self.world.objects.get(idx) {
                if self.world.god_level < crate::world::inventory::actions::GOD_MAINTENANCE && !self.demo {
                    match self.build.props.get(&obj.full_id) {
                        Some(props)
                            if !crate::world::inventory::actions::can_copy_object(
                                props.owner_id,
                                props.owner_mask,
                                self.world.agent_id,
                            ) =>
                        {
                            let _ = reply_tx.send(Err(McpError::PermissionDenied(format!("prim {lid} lacks Copy permission"))));
                            return;
                        }
                        None => {
                            let _ = reply_tx.send(Err(McpError::PermissionDenied(format!(
                                "prim {lid} properties are not loaded yet to verify Copy permission; inspect or select it first"
                            ))));
                            return;
                        }
                        Some(_) => {}
                    }
                }
                let (wpos, _) = super::perception::resolve_object_world_pose(&self.world, idx).unwrap_or((obj.position, obj.rotation));
                expected_positions.push(wpos + off_v);
            }
        }

        let known_ids: HashSet<u32> = self
            .world
            .objects
            .iter()
            .filter(|(_, o)| o.key.region == handle)
            .map(|(_, o)| o.key.local_id)
            .collect();

        let group_id = self.world.group_for_rez(false);
        const FLAGS_CREATE_SELECTED: u32 = 0x02;
        if let Err(e) = self.mcp_send(NetCommand::Build(BuildCmd::Duplicate {
            handle,
            local_ids: local_ids.clone(),
            offset: Vec3::from_array(offset),
            flags: if select_copy { FLAGS_CREATE_SELECTED } else { 0 },
            group_id,
        })) {
            let _ = reply_tx.send(Err(e));
            return;
        }

        self.mcp_bridge.pending_duplicates.push_back(PendingDuplicate {
            region: handle,
            known_ids,
            expected_positions,
            probed_uuids: HashSet::new(),
            confirmed: Vec::new(),
            expected_count: local_ids.len(),
            last_polled: None,
            started: Instant::now(),
            deadline: Duration::from_millis(timeout_ms.clamp(300, 10_000)),
            reply_tx,
        });
    }

    pub(super) fn poll_mcp_prim_duplicate(&mut self) {
        let now = Instant::now();
        for mut p in std::mem::take(&mut self.mcp_bridge.pending_duplicates) {
            let expired = now.duration_since(p.started) >= p.deadline;
            if !expired
                && p.last_polled
                    .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(50))
            {
                self.mcp_bridge.pending_duplicates.push_back(p);
                continue;
            }
            p.last_polled = Some(now);
            let mut to_probe = Vec::new();
            let mut newly_confirmed = Vec::new();
            for (idx, o) in self.world.objects.iter() {
                if o.key.region != p.region
                    || o.is_avatar()
                    || p.known_ids.contains(&o.key.local_id)
                    || self.mcp_bridge.claimed_duplicate_ids.contains(&o.key.local_id)
                    || p.confirmed.iter().any(|(lid, _, _)| *lid == o.key.local_id)
                {
                    continue;
                }
                let (wpos, _) = super::perception::resolve_object_world_pose(&self.world, idx).unwrap_or((o.position, o.rotation));
                let near_expected = p.expected_positions.iter().any(|exp| (wpos - *exp).length() <= 3.0);
                if !near_expected {
                    continue;
                }
                let owner_ok = if self.demo {
                    true
                } else {
                    let owner = self.linkset_owner(idx);
                    if owner.is_nil() {
                        if !p.probed_uuids.contains(&o.full_id) {
                            to_probe.push(o.full_id);
                        }
                        false
                    } else {
                        owner == self.world.agent_id
                    }
                };
                if owner_ok {
                    newly_confirmed.push((o.key.local_id, o.full_id, [o.position.x, o.position.y, o.position.z]));
                }
            }
            for uid in to_probe {
                p.probed_uuids.insert(uid);
                self.send(NetCommand::RequestObjectProperties {
                    handle: p.region,
                    object: uid,
                });
            }
            for entry in newly_confirmed {
                self.mcp_bridge.claimed_duplicate_ids.insert(entry.0);
                p.confirmed.push(entry);
            }
            if p.confirmed.len() >= p.expected_count || expired {
                let confirmed_all = p.confirmed.len() >= p.expected_count;
                p.confirmed.sort_by_key(|(lid, _, _)| *lid);
                let created: Vec<Value> = p
                    .confirmed
                    .into_iter()
                    .map(|(local_id, object_uuid, position)| {
                        json!({
                            "local_id": local_id,
                            "object_uuid": object_uuid.to_string(),
                            "position": position,
                        })
                    })
                    .collect();
                let _ = p.reply_tx.send(Ok(ViewerResponse::Json(json!({
                    "ok": confirmed_all,
                    "confirmed": confirmed_all,
                    "timed_out": !confirmed_all,
                    "expected_count": p.expected_count,
                    "duplicated_count": created.len(),
                    "created": created,
                }))));
            } else {
                self.mcp_bridge.pending_duplicates.push_back(p);
            }
        }
        if self.mcp_bridge.pending_duplicates.is_empty() {
            self.mcp_bridge.claimed_duplicate_ids.clear();
        }
    }

    pub(super) fn handle_mcp_prim_select(&mut self, action: &str, local_ids: Vec<u32>, extend: bool) -> Result<ViewerResponse, McpError> {
        if action.eq_ignore_ascii_case("deselect") {
            if local_ids.is_empty() {
                self.build.deselect_all(&self.world);
            } else {
                let mut keys = Vec::new();
                for &lid in &local_ids {
                    let (idx, _) = self.resolve_prim_by_local_id(lid)?;
                    if let Some(o) = self.world.objects.get(idx) {
                        keys.push(o.key);
                    }
                }
                self.build.deselect(&self.world, &keys);
            }
            self.flush_build();
        } else {
            let mut idxs = Vec::with_capacity(local_ids.len());
            for &lid in &local_ids {
                let (idx, _) = self.resolve_prim_by_local_id(lid)?;
                idxs.push(idx);
            }
            if !extend {
                self.build.deselect_all(&self.world);
            }
            self.build.select_many(&mut self.world, &self.settings.build, &idxs);
            self.flush_build();
        }

        let selected: Vec<u32> = self.build.selection.iter().map(|k| k.local_id).collect();
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "count": selected.len(),
            "selected_local_ids": selected,
        })))
    }

    pub(super) fn handle_mcp_linkset_transform(
        &mut self,
        root_local_id: Option<u32>,
        local_ids: Vec<u32>,
        translate: Option<[f32; 3]>,
        rotate_deg: Option<[f32; 3]>,
        pivot: Option<[f32; 3]>,
        scale_factor: Option<[f32; 3]>,
    ) -> Result<ViewerResponse, McpError> {
        let Some(handle) = self.world.main_region else {
            return Err(McpError::NotInWorld);
        };

        let mut target_idxs = Vec::new();
        if let Some(root_lid) = root_local_id {
            let (root_idx, _) = self.resolve_prim_by_local_id(root_lid)?;
            target_idxs.push(root_idx);
            if let Some(root_key) = self.world.objects.get(root_idx).map(|o| o.key) {
                for &ci in self.world.objects.children_of(&root_key) {
                    if !target_idxs.contains(&ci) {
                        target_idxs.push(ci);
                    }
                }
            }
        } else {
            for lid in &local_ids {
                let (idx, _) = self.resolve_prim_by_local_id(*lid)?;
                if !target_idxs.contains(&idx) {
                    target_idxs.push(idx);
                }
            }
        }

        let mut targets = Vec::with_capacity(target_idxs.len());
        for &idx in &target_idxs {
            self.check_object_modify_permission(idx)?;
            if let Some(o) = self.world.objects.get(idx) {
                let (parent_world_pos, parent_world_rot) = if o.parent_id == 0 {
                    (Vec3::ZERO, Quat::IDENTITY)
                } else {
                    self.world
                        .objects
                        .index_of(&crate::world::objects::ObjKey {
                            region: o.key.region,
                            local_id: o.parent_id,
                        })
                        .and_then(|pi| self.world.objects.get(pi))
                        .map(|p| (p.position, p.rotation))
                        .unwrap_or((Vec3::ZERO, Quat::IDENTITY))
                };
                targets.push(GroupTransformTarget {
                    local_id: o.key.local_id,
                    is_root: o.parent_id == 0,
                    parent_local_id: o.parent_id,
                    parent_world_pos,
                    parent_world_rot,
                    position: o.position,
                    rotation: o.rotation,
                    scale: o.scale,
                });
            }
        }

        let check_vec3 = |v: Option<[f32; 3]>, name: &str| -> Result<(), McpError> {
            if let Some(arr) = v
                && !arr.iter().all(|c| c.is_finite())
            {
                return Err(McpError::InvalidParams(format!("'{name}' must contain only finite numbers")));
            }
            Ok(())
        };
        check_vec3(translate, "translate")?;
        check_vec3(rotate_deg, "rotate_deg")?;
        check_vec3(pivot, "pivot")?;
        check_vec3(scale_factor, "scale_factor")?;

        let computed = compute_group_transforms(&targets, translate, rotate_deg, pivot, scale_factor);
        let mut updates = Vec::with_capacity(computed.len());
        let mut new_poses = Vec::with_capacity(computed.len());
        for (upd, new_pos, new_rot, new_scale) in computed {
            updates.push(upd);
            new_poses.push((new_pos, new_rot, new_scale));
        }

        self.mcp_send(NetCommand::Build(BuildCmd::Transform { handle, updates }))?;
        for (i, (new_pos, new_rot, new_scale)) in new_poses.into_iter().enumerate() {
            if let Some(o) = self.world.objects.get_mut(target_idxs[i]) {
                o.position = new_pos;
                o.rotation = new_rot;
                o.scale = new_scale;
            }
        }
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "transformed_count": target_idxs.len(),
            "local_ids": target_idxs.iter().filter_map(|&i| self.world.objects.get(i).map(|o| o.key.local_id)).collect::<Vec<_>>(),
        })))
    }

    pub(super) fn handle_mcp_build_transaction(&mut self, ops: Vec<Value>, dry_run: bool) -> Result<ViewerResponse, McpError> {
        let Some(handle) = self.world.main_region else {
            return Err(McpError::NotInWorld);
        };
        if ops.is_empty() || ops.len() > 128 {
            return Err(McpError::InvalidParams("ops must contain 1..=128 operations".into()));
        }

        // Preflight & snapshot all touched local_ids before any mutation.
        let mut snapshots: HashMap<u32, PrimSnapshot> = HashMap::new();
        let mut op_local_ids: Vec<u32> = Vec::with_capacity(ops.len());
        for (i, op) in ops.iter().enumerate() {
            let kind = op
                .get("op")
                .and_then(Value::as_str)
                .ok_or_else(|| McpError::InvalidParams(format!("op[{i}] missing string 'op'")))?;
            if !matches!(
                kind,
                "transform" | "shape" | "material" | "gltf_material" | "metadata" | "physics" | "prim_media"
            ) {
                return Err(McpError::InvalidParams(format!("op[{i}] unknown op '{kind}'")));
            }
            let raw_lid = op
                .get("local_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| McpError::InvalidParams(format!("op[{i}] missing 'local_id'")))?;
            let local_id =
                u32::try_from(raw_lid).map_err(|_| McpError::InvalidParams(format!("op[{i}] local_id ({raw_lid}) exceeds u32::MAX")))?;
            op_local_ids.push(local_id);
            let (idx, _) = self.resolve_prim_by_local_id(local_id)?;
            self.check_object_modify_permission(idx)?;
            let obj_uuid = self
                .world
                .objects
                .get(idx)
                .ok_or_else(|| McpError::InvalidParams(format!("prim {local_id} not found")))?
                .full_id;
            let num_faces = self.build.num_faces(&self.world, idx).max(1);

            // Verify rollback preconditions before mutating anything.
            let touches_metadata =
                kind == "metadata" || (kind == "transform" && (op.get("name").is_some() || op.get("description").is_some()));
            if touches_metadata && !self.demo && !self.build.props.contains_key(&obj_uuid) {
                self.send(NetCommand::RequestObjectProperties { handle, object: obj_uuid });
                return Err(McpError::InvalidParams(format!(
                    "op[{i}]: object properties for local_id {local_id} are not cached yet for transactional metadata rollback; retry shortly"
                )));
            }
            if kind == "prim_media" {
                let has_media = self.world.objects.get(idx).is_some_and(|o| {
                    !o.media_url.is_empty()
                        || o.te
                            .as_ref()
                            .is_some_and(|te| te.faces.iter().any(|f| f.media_flags & crate::build::materials::MF_HAS_MEDIA != 0))
                });
                if has_media && self.build.object_media(&self.media, &obj_uuid).is_none() {
                    self.build.media_get(&self.world, idx);
                    self.flush_build();
                    return Err(McpError::InvalidParams(format!(
                        "op[{i}]: existing media data for local_id {local_id} is not cached yet; retry shortly"
                    )));
                }
            }
            if kind == "physics" {
                let has_params = op.get("shape_type").is_some()
                    || op.get("density").is_some()
                    || op.get("friction").is_some()
                    || op.get("restitution").is_some()
                    || op.get("gravity_multiplier").is_some();
                if has_params && !self.demo && !self.build.physics.contains_key(&obj_uuid) {
                    self.build.request_physics_data(handle, obj_uuid);
                    self.flush_build();
                    return Err(McpError::InvalidParams(format!(
                        "op[{i}]: physics parameters for local_id {local_id} are not cached yet for rollback; retry shortly"
                    )));
                }
            }

            // Preflight referenced inventory assets BEFORE any mutation: validate
            // ownership/permissions/type and refuse no-copy items whose consumption
            // cannot be rolled back if a later op fails.
            let preflight_assets: Vec<(Option<&Value>, i32, &str)> = match kind {
                "shape" => vec![(op.get("texture_id"), 0, "texture")],
                "material" => vec![(op.get("texture_id"), 0, "texture"), (op.get("material_id"), 57, "material")],
                "gltf_material" => vec![
                    (op.get("asset_id").or_else(|| op.get("material_id")), 57, "material"),
                    (op.get("base_color_texture"), 0, "texture"),
                    (op.get("normal_texture"), 0, "texture"),
                    (op.get("metallic_roughness_texture"), 0, "texture"),
                    (op.get("emissive_texture"), 0, "texture"),
                ],
                _ => Vec::new(),
            };
            for (raw_val, expected_type, kind_label) in preflight_assets {
                let Some(val) = raw_val.filter(|v| !v.is_null()) else {
                    continue;
                };
                let uuid = parse_uuid_value(val, kind_label)?;
                let (_, to_admit) = self.resolve_prim_asset_candidate(idx, uuid, expected_type, kind_label)?;
                if let Some(item_id) = to_admit
                    && self.world.god_level == 0
                    && let Some(item) = self.world.inventory.items.get(&item_id)
                {
                    let mask = crate::world::inventory::actions::agent_mask(item, self.world.agent_id);
                    if (mask & crate::world::inventory::actions::COPY) == 0 {
                        return Err(McpError::PermissionDenied(format!(
                            "op[{i}]: no-copy {kind_label} '{}' cannot be used inside build_transaction because rollback cannot restore consumed no-copy items",
                            item.name
                        )));
                    }
                }
            }

            // Preflight legacy face materials BEFORE any mutation so an uncached
            // material triggers a region fetch cleanly without partial commits.
            let mut op_legacy_faces: Vec<u8> = Vec::new();
            if kind == "material" && op.get("alpha_mode").is_some() {
                let faces_here = num_faces.min(aurora_prim::te::MAX_TES);
                let face_opt = parse_tx_face_i32(op.get("face"))?;
                let target_faces: Vec<usize> = match face_opt {
                    Some(f) if f >= 0 && (f as usize) < faces_here => vec![f as usize],
                    Some(f) if f >= 0 => {
                        return Err(McpError::InvalidParams(format!(
                            "op[{i}]: face {f} does not exist: this prim has {faces_here} faces (0..{})",
                            faces_here - 1
                        )));
                    }
                    _ => (0..faces_here).collect(),
                };
                let region_cap = self.world.regions.get(&handle).and_then(|r| {
                    r.caps.get("RenderMaterials").map(|url| crate::scene::legacy_mat::RegionCap {
                        url,
                        limits: r.materials_limits,
                    })
                });
                let mut any_loading = false;
                for &fi in &target_faces {
                    let face_u8 = fi as u8;
                    op_legacy_faces.push(face_u8);
                    let tf_mat_id = self
                        .world
                        .objects
                        .get(idx)
                        .and_then(|o| o.te.as_ref())
                        .and_then(|t| t.faces.get(fi))
                        .map(|tf| tf.material_id)
                        .unwrap_or_default();
                    let pending = self
                        .build
                        .ui
                        .legacy_pending
                        .get(&(obj_uuid, face_u8))
                        .filter(|(old, _)| *old == tf_mat_id)
                        .and_then(|(_, m)| m.clone());
                    if pending.is_none() && !tf_mat_id.is_nil() && self.scene.legacy_mats.get(&tf_mat_id, region_cap).is_none() {
                        any_loading = true;
                    }
                }
                if any_loading {
                    return Err(McpError::Internal(format!(
                        "op[{i}]: existing face material for local_id {local_id} is still loading; requested fetch from region — retry shortly"
                    )));
                }
            }

            let snap = snapshots.entry(local_id).or_insert_with(|| {
                let o = self.world.objects.get(idx).expect("checked");
                let props = self.build.props.get(&obj_uuid);
                let faces_count = num_faces.min(aurora_prim::te::MAX_TES);
                let mut legacy_faces = Vec::with_capacity(faces_count);
                for fi in 0..faces_count {
                    let face_u8 = fi as u8;
                    let tf_mat_id =
                        o.te.as_ref()
                            .and_then(|t| t.faces.get(fi))
                            .map(|tf| tf.material_id)
                            .unwrap_or_default();
                    let pending = self
                        .build
                        .ui
                        .legacy_pending
                        .get(&(obj_uuid, face_u8))
                        .filter(|(old, _)| *old == tf_mat_id)
                        .and_then(|(_, m)| m.clone());
                    let legacy = pending.or_else(|| {
                        (!tf_mat_id.is_nil())
                            .then(|| self.scene.legacy_mats.peek(&tf_mat_id).map(|m| (*m).clone()))
                            .flatten()
                    });
                    legacy_faces.push((face_u8, tf_mat_id, legacy));
                }
                let is_root = o.parent_id == 0;
                let linked_children = if is_root {
                    self.world
                        .objects
                        .iter()
                        .filter(|(_, child)| child.key.region == handle && child.parent_id == local_id)
                        .map(|(cidx, child)| (child.key.local_id, cidx, child.position, child.rotation, child.scale))
                        .collect()
                } else {
                    Vec::new()
                };
                PrimSnapshot {
                    idx,
                    local_id,
                    object_uuid: obj_uuid,
                    position: o.position,
                    rotation: o.rotation,
                    scale: o.scale,
                    volume: o.volume,
                    te: o.te.clone(),
                    media_url: o.media_url.clone(),
                    gltf_asset: (!o.extra.render_materials.is_empty()).then(|| o.extra.render_materials.clone()),
                    gltf_overrides: self.world.gltf_overrides.get(&o.key).cloned(),
                    physics_flags: o.update_flags,
                    physics_params: self.build.physics.get(&obj_uuid).copied(),
                    name: props.map(|p| p.name.clone()),
                    description: props.map(|p| p.description.clone()),
                    media_data: self.build.object_media(&self.media, &obj_uuid).cloned(),
                    legacy_faces,
                    was_animated_mesh: super::object_is_animated_mesh(o),
                    num_faces,
                    touched_te: false,
                    touched_metadata: false,
                    touched_physics_params: false,
                    touched_animated_mesh: false,
                    touched_media: false,
                    touched_gltf: false,
                    touched_legacy: false,
                    touched_legacy_faces: Vec::new(),
                    linked_root_moved: false,
                    root_only_moved: false,
                    linked_children,
                }
            });
            match kind {
                "metadata" => snap.touched_metadata = true,
                "shape" => {
                    if op.get("color").is_some() || op.get("texture_id").is_some() {
                        snap.touched_te = true;
                    }
                }
                "transform" => {
                    if op.get("name").is_some() || op.get("description").is_some() {
                        snap.touched_metadata = true;
                    }
                    let has_pose = op.get("position").is_some()
                        || op.get("rotation_quat").is_some()
                        || op.get("rotation_euler_deg").is_some()
                        || op.get("scale").is_some();
                    if has_pose && self.world.objects.get(idx).is_some_and(|o| o.parent_id == 0) {
                        if op.get("root_only").and_then(Value::as_bool).unwrap_or(false) {
                            snap.root_only_moved = true;
                        } else {
                            snap.linked_root_moved = true;
                        }
                    }
                }
                "physics" => {
                    snap.touched_physics_params = true;
                    if op.get("animated_mesh").is_some() {
                        snap.touched_animated_mesh = true;
                    }
                }
                "prim_media" => snap.touched_media = true,
                "gltf_material" => snap.touched_gltf = true,
                "material" => {
                    if op.get("texture_id").is_some()
                        || op.get("color").is_some()
                        || op.get("repeats").is_some()
                        || op.get("offsets").is_some()
                        || op.get("rotation_rad").is_some()
                        || op.get("glow").is_some()
                        || op.get("fullbright").is_some()
                        || op.get("bump_shiny").is_some()
                    {
                        snap.touched_te = true;
                    }
                    if op.get("material_id").is_some() {
                        snap.touched_gltf = true;
                    }
                    if op.get("alpha_mode").is_some() {
                        snap.touched_legacy = true;
                        for f in op_legacy_faces {
                            if !snap.touched_legacy_faces.contains(&f) {
                                snap.touched_legacy_faces.push(f);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if dry_run {
            let mut ids: Vec<u32> = snapshots.keys().copied().collect();
            ids.sort_unstable();
            return Ok(ViewerResponse::Json(json!({
                "ok": true,
                "dry_run": true,
                "validated_ops": ops.len(),
                "affected_local_ids": ids,
            })));
        }

        let mut results = Vec::with_capacity(ops.len());
        let mut applied_ids: Vec<u32> = Vec::new();
        for (i, (op, local_id)) in ops.iter().zip(op_local_ids).enumerate() {
            let res = self.execute_build_tx_op(op, local_id);
            match res {
                Ok(v) => {
                    if !applied_ids.contains(&local_id) {
                        applied_ids.push(local_id);
                    }
                    results.push(v);
                }
                Err(err) => {
                    // Roll back previously modified prims in reverse order.
                    for rid in applied_ids.into_iter().rev() {
                        if let Some(snap) = snapshots.get(&rid) {
                            self.restore_prim_snapshot(handle, snap);
                        }
                    }
                    return Ok(ViewerResponse::Json(json!({
                        "ok": false,
                        "rolled_back": true,
                        "failed_op_index": i,
                        "error": err.to_string(),
                    })));
                }
            }
        }

        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "committed_ops": results.len(),
            "results": results,
        })))
    }

    fn execute_build_tx_op(&mut self, op: &Value, local_id: u32) -> Result<Value, McpError> {
        let kind = op["op"].as_str().unwrap_or("");
        let resp = match kind {
            "transform" => {
                let spec = PrimTransformSpec {
                    local_id,
                    position: json_f32_3(op.get("position"), "position")?,
                    rotation_quat: json_f32_4(op.get("rotation_quat"), "rotation_quat")?,
                    rotation_euler_deg: json_f32_3(op.get("rotation_euler_deg"), "rotation_euler_deg")?,
                    scale: json_f32_3(op.get("scale"), "scale")?,
                    name: op.get("name").and_then(Value::as_str).map(str::to_owned),
                    description: op.get("description").and_then(Value::as_str).map(str::to_owned),
                    root_only: op.get("root_only").and_then(Value::as_bool).unwrap_or(false),
                };
                self.handle_mcp_prim_transform(vec![spec])?
            }
            "shape" => {
                let pair = |k: &str| -> Option<[f32; 2]> {
                    let a = op.get(k)?.as_array()?;
                    Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32])
                };
                let color = json_f32_4(op.get("color"), "color")?;
                let tex = op.get("texture_id").map(|v| parse_uuid_value(v, "texture_id")).transpose()?;
                self.handle_mcp_prim_set_shape(
                    local_id,
                    pair("path_cut"),
                    pair("profile_cut"),
                    op.get("hollow").and_then(Value::as_f64).map(|v| v as f32),
                    pair("twist"),
                    color,
                    tex,
                )?
            }
            "material" => {
                let pair = |k: &str| -> Option<[f32; 2]> {
                    let a = op.get(k)?.as_array()?;
                    Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32])
                };
                self.handle_mcp_prim_set_material(
                    local_id,
                    parse_tx_face_i32(op.get("face"))?,
                    op.get("texture_id").map(|v| parse_uuid_value(v, "texture_id")).transpose()?,
                    op.get("material_id").map(|v| parse_uuid_value(v, "material_id")).transpose()?,
                    json_f32_4(op.get("color"), "color")?,
                    pair("repeats"),
                    pair("offsets"),
                    op.get("rotation_rad").and_then(Value::as_f64).map(|v| v as f32),
                    op.get("glow").and_then(Value::as_f64).map(|v| v as f32),
                    op.get("fullbright").and_then(Value::as_bool),
                    op.get("alpha_mode").and_then(Value::as_u64).map(|v| v as u8),
                    op.get("bump_shiny").and_then(Value::as_u64).map(|v| v as u8),
                )?
            }
            "gltf_material" => self.handle_mcp_prim_set_gltf_material(
                local_id,
                parse_tx_face_i32(op.get("face"))?,
                op.get("asset_id")
                    .or_else(|| op.get("material_id"))
                    .map(|v| parse_uuid_value(v, "asset_id"))
                    .transpose()?,
                op.get("clear_override").and_then(Value::as_bool).unwrap_or(false),
                op,
            )?,
            "metadata" => self.handle_mcp_prim_set_metadata(
                local_id,
                op.get("name").and_then(Value::as_str),
                op.get("description").and_then(Value::as_str),
            )?,
            "physics" => {
                let Some(handle) = self.world.main_region else {
                    return Err(McpError::NotInWorld);
                };
                let (idx, _) = self.resolve_prim_by_local_id(local_id)?;
                let object_uuid = self
                    .world
                    .objects
                    .get(idx)
                    .ok_or_else(|| McpError::InvalidParams(format!("prim {local_id} not found")))?
                    .full_id;
                let shape_type = match op.get("shape_type").and_then(Value::as_str) {
                    Some(st) => match st.trim().to_ascii_lowercase().as_str() {
                        "prim" => Some(0),
                        "none" => Some(1),
                        "convex_hull" | "convexhull" | "hull" => Some(2),
                        other => {
                            return Err(McpError::InvalidParams(format!(
                                "Unknown physics shape_type '{other}'. Use prim, none, or convex_hull."
                            )));
                        }
                    },
                    None => None,
                };
                let density = op.get("density").and_then(Value::as_f64).map(|v| v as f32);
                let friction = op.get("friction").and_then(Value::as_f64).map(|v| v as f32);
                let restitution = op.get("restitution").and_then(Value::as_f64).map(|v| v as f32);
                let gravity_multiplier = op.get("gravity_multiplier").and_then(Value::as_f64).map(|v| v as f32);
                let has_physics_params = shape_type.is_some()
                    || density.is_some()
                    || friction.is_some()
                    || restitution.is_some()
                    || gravity_multiplier.is_some();
                let all_five = shape_type.is_some()
                    && density.is_some()
                    && friction.is_some()
                    && restitution.is_some()
                    && gravity_multiplier.is_some();
                let all_materials = density.is_some() && friction.is_some() && restitution.is_some() && gravity_multiplier.is_some();
                let cached = self.build.physics.get(&object_uuid).copied();
                let materials_ok = all_materials || self.build.physics_materials_known.contains(&object_uuid);
                if has_physics_params && !all_five && !(cached.is_some() && materials_ok) {
                    self.build.request_physics_data(handle, object_uuid);
                    self.flush_build();
                    return Err(McpError::InvalidParams(format!(
                        "physics data for local_id {local_id} is not cached yet; retry after fetch or use prim_set_physics_properties"
                    )));
                }
                self.apply_mcp_physics_edit(
                    handle,
                    local_id,
                    op.get("physics").and_then(Value::as_bool),
                    op.get("temporary").and_then(Value::as_bool),
                    op.get("phantom").and_then(Value::as_bool),
                    shape_type,
                    density,
                    friction,
                    restitution,
                    gravity_multiplier,
                    op.get("animated_mesh").and_then(Value::as_bool),
                    cached,
                )?
            }
            "prim_media" => self.handle_mcp_prim_set_media(
                local_id,
                parse_tx_face_u8(op.get("face"))?,
                op.get("clear").and_then(Value::as_bool).unwrap_or(false),
                op,
            )?,
            other => return Err(McpError::InvalidParams(format!("unknown tx op '{other}'"))),
        };
        Ok(match resp {
            ViewerResponse::Json(v) => v,
            _ => json!({ "ok": true, "local_id": local_id }),
        })
    }

    fn restore_prim_snapshot(&mut self, handle: RegionHandle, snap: &PrimSnapshot) {
        if let Some(o) = self.world.objects.get_mut(snap.idx) {
            o.position = snap.position;
            o.rotation = snap.rotation;
            o.scale = snap.scale;
            o.update_flags = snap.physics_flags;
            if let Some(te) = &snap.te {
                o.te = Some(Arc::clone(te));
                o.material_dirty = true;
            } else if snap.touched_te {
                o.te = None;
                o.material_dirty = true;
            }
        }
        let restore_linked = snap.linked_root_moved && !snap.root_only_moved;
        let mut updates = vec![TransformUpdate {
            local_id: snap.local_id,
            position: Some(snap.position),
            rotation: Some(snap.rotation),
            scale: Some(snap.scale),
            linked: restore_linked,
            uniform: false,
        }];
        if snap.linked_root_moved || snap.root_only_moved {
            for &(clid, cidx, cpos, crot, cscale) in &snap.linked_children {
                if let Some(child) = self.world.objects.get_mut(cidx)
                    && child.key.region == handle
                    && child.key.local_id == clid
                {
                    child.position = cpos;
                    child.rotation = crot;
                    child.scale = cscale;
                }
                if !restore_linked {
                    updates.push(TransformUpdate {
                        local_id: clid,
                        position: Some(cpos),
                        rotation: Some(crot),
                        scale: Some(cscale),
                        linked: false,
                        uniform: false,
                    });
                }
            }
        }
        self.send(NetCommand::Build(BuildCmd::Transform { handle, updates }));
        self.build.set_shape(&mut self.world, snap.idx, snap.volume);
        if let Some(te) = &snap.te {
            let num_faces = self.build.num_faces(&self.world, snap.idx);
            let packed = aurora_prim::te::pack_texture_entry(te, num_faces);
            self.send(NetCommand::Build(BuildCmd::SetTextures {
                handle,
                local_id: snap.local_id,
                media_url: snap.media_url.clone(),
                texture_entry: packed,
            }));
        } else if snap.touched_te {
            let num_faces = self.build.num_faces(&self.world, snap.idx);
            let default_te = aurora_prim::TextureEntry::default();
            let packed = aurora_prim::te::pack_texture_entry(&default_te, num_faces);
            self.send(NetCommand::Build(BuildCmd::SetTextures {
                handle,
                local_id: snap.local_id,
                media_url: snap.media_url.clone(),
                texture_entry: packed,
            }));
        }
        if snap.touched_metadata {
            if let Some(name) = &snap.name {
                if let Some(props) = self.build.props.get_mut(&snap.object_uuid) {
                    props.name = name.clone();
                }
                self.send(NetCommand::Build(BuildCmd::SetName {
                    handle,
                    local_ids: vec![snap.local_id],
                    name: name.clone(),
                }));
            }
            if let Some(desc) = &snap.description {
                if let Some(props) = self.build.props.get_mut(&snap.object_uuid) {
                    props.description = desc.clone();
                }
                self.send(NetCommand::Build(BuildCmd::SetDescription {
                    handle,
                    local_ids: vec![snap.local_id],
                    description: desc.clone(),
                }));
            }
        }
        let phys_flag = (snap.physics_flags & crate::build::edits::FLAGS_USE_PHYSICS) != 0;
        let temp_flag = (snap.physics_flags & crate::build::edits::FLAGS_TEMPORARY_ON_REZ) != 0;
        let phan_flag = (snap.physics_flags & crate::build::edits::FLAGS_PHANTOM) != 0;
        if snap.touched_physics_params
            && let Some(params) = snap.physics_params
        {
            self.build.physics.insert(snap.object_uuid, params);
            self.send(NetCommand::Build(BuildCmd::SetPhysicsParams {
                handle,
                local_id: snap.local_id,
                physics: phys_flag,
                temporary: temp_flag,
                phantom: phan_flag,
                params,
            }));
        } else {
            self.send(NetCommand::Build(BuildCmd::SetFlags {
                handle,
                local_id: snap.local_id,
                physics: phys_flag,
                temporary: temp_flag,
                phantom: phan_flag,
            }));
        }
        if snap.touched_media {
            let restored_media = snap.media_data.clone().unwrap_or_else(|| {
                let mut faces = Vec::with_capacity(snap.num_faces);
                faces.resize_with(snap.num_faces, || None);
                crate::media::entry::ObjectMediaData { version: 0, faces }
            });
            self.build.media_update(&self.world, snap.idx, &restored_media);
            self.build.ui.media_data.insert(snap.object_uuid, restored_media.clone());
            self.media.set_object_media(snap.object_uuid, restored_media, self.demo);
        }
        if snap.touched_gltf {
            let faces_count = snap.num_faces.min(aurora_prim::te::MAX_TES);
            let mut updates = Vec::with_capacity(faces_count);
            for f in 0..faces_count as u8 {
                let asset = snap
                    .gltf_asset
                    .as_ref()
                    .and_then(|list| list.iter().find(|(fi, _)| *fi == f || *fi == u8::MAX).map(|(_, id)| *id))
                    .unwrap_or_else(Uuid::nil);
                let over = snap
                    .gltf_overrides
                    .as_ref()
                    .and_then(|list| list.iter().find(|(fi, _)| *fi == f).map(|(_, ov)| ov.clone()));
                updates.push(GltfUpdate {
                    object: snap.idx,
                    face: f,
                    asset: Some(asset),
                    over,
                });
            }
            self.build.gltf_update(&mut self.world, updates);
        }
        if snap.touched_legacy {
            let mut puts = Vec::with_capacity(snap.touched_legacy_faces.len());
            for (face_u8, tf_mat_id, legacy) in &snap.legacy_faces {
                if !snap.touched_legacy_faces.contains(face_u8) {
                    continue;
                }
                self.build
                    .ui
                    .legacy_pending
                    .insert((snap.object_uuid, *face_u8), (*tf_mat_id, legacy.clone()));
                puts.push((snap.idx, *face_u8, legacy.clone()));
            }
            if !puts.is_empty() {
                self.build.legacy_put(&self.world, puts);
            }
        }
        if snap.touched_animated_mesh {
            let currently_animated = self.world.objects.get(snap.idx).is_some_and(super::object_is_animated_mesh);
            if currently_animated != snap.was_animated_mesh {
                let _ = self.handle_mcp_set_animated_mesh(snap.local_id, snap.was_animated_mesh);
            }
        }
        self.flush_build();
    }

    fn resolve_script_item(
        &self,
        local_id: Option<u32>,
        object_uuid: Option<Uuid>,
        item_id: Option<Uuid>,
        script_name: Option<&str>,
    ) -> Result<(RegionHandle, Uuid, Uuid), McpError> {
        let Some(handle) = self.world.main_region else {
            return Err(McpError::NotInWorld);
        };
        let idx = if let Some(lid) = local_id {
            self.resolve_prim_by_local_id(lid)?.0
        } else if let Some(uid) = object_uuid {
            self.world
                .objects
                .index_of_uuid(&uid)
                .ok_or_else(|| McpError::InvalidParams(format!("Object {uid} not found in region")))?
        } else {
            return Err(McpError::InvalidParams("provide 'local_id' or 'object_uuid'".into()));
        };
        self.check_object_modify_permission(idx)?;
        let Some(obj) = self.world.objects.get(idx) else {
            return Err(McpError::InvalidParams("Object not found".into()));
        };
        let obj_uuid = obj.full_id;

        if let Some(id) = item_id {
            return Ok((handle, obj_uuid, id));
        }
        let target_name = script_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| McpError::InvalidParams("provide 'item_id' or 'script_name'".into()))?;
        let Some(task_inv) = self.build.contents.objects.get(&obj_uuid) else {
            return Err(McpError::InvalidParams(
                "object inventory not loaded yet: call `object_contents` or `lsl_inspect_object_scripts` first, or pass `item_id`".into(),
            ));
        };
        let matches: Vec<&aurora_net::build::TaskItem> = task_inv
            .items
            .iter()
            .filter(|it| !it.is_folder && it.asset_type == 10 && it.name == target_name)
            .collect();
        match matches[..] {
            [one] => Ok((handle, obj_uuid, one.item_id)),
            [] => Err(McpError::InvalidParams(format!(
                "no script named '{target_name}' found in object {obj_uuid}"
            ))),
            _ => Err(McpError::InvalidParams(format!(
                "multiple scripts named '{target_name}' in object {obj_uuid}; pass explicit 'item_id'"
            ))),
        }
    }

    pub(super) fn handle_mcp_script_reset(
        &mut self,
        local_id: Option<u32>,
        object_uuid: Option<Uuid>,
        item_id: Option<Uuid>,
        script_name: Option<&str>,
    ) -> Result<ViewerResponse, McpError> {
        let (handle, obj_uuid, script_id) = self.resolve_script_item(local_id, object_uuid, item_id, script_name)?;
        self.mcp_send(NetCommand::Build(BuildCmd::ScriptReset {
            handle,
            object_id: obj_uuid,
            item_id: script_id,
        }))?;
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "reset": true,
            "object_uuid": obj_uuid.to_string(),
            "item_id": script_id.to_string(),
        })))
    }

    pub(super) fn handle_mcp_script_set_running(
        &mut self,
        local_id: Option<u32>,
        object_uuid: Option<Uuid>,
        item_id: Option<Uuid>,
        script_name: Option<&str>,
        running: bool,
    ) -> Result<ViewerResponse, McpError> {
        let (handle, obj_uuid, script_id) = self.resolve_script_item(local_id, object_uuid, item_id, script_name)?;
        self.mcp_send(NetCommand::Build(BuildCmd::SetScriptRunning {
            handle,
            object_id: obj_uuid,
            item_id: script_id,
            running,
        }))?;
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "object_uuid": obj_uuid.to_string(),
            "item_id": script_id.to_string(),
            "running": running,
        })))
    }

    /// Non-consuming preflight resolution for an inventory item (or admitted
    /// asset UUID) before applying a texture, mesh, or glTF material to a prim.
    /// Returns `(resolved_asset_uuid, optional_inventory_item_to_admit)` without
    /// consuming any no-copy item so callers with multiple slots can validate
    /// and deduplicate all inputs before admitting any item.
    fn resolve_prim_asset_candidate(
        &mut self,
        idx: usize,
        id: Uuid,
        expected_asset_type: i32,
        kind_label: &str,
    ) -> Result<(Uuid, Option<Uuid>), McpError> {
        if crate::build::contents_drop::attachment_locked(&self.world, idx) {
            return Err(McpError::PermissionDenied("RLVa locks this attachment".into()));
        }
        const MEDIA_TEXTURE: Uuid = Uuid::from_u128(0x8b5fec65_8d8d_9dc5_cda8_8fdf2716e361);
        let is_builtin_default = id.is_nil()
            || (expected_asset_type == 0
                && matches!(
                    id,
                    aurora_prim::te::DEFAULT_TEXTURE
                        | aurora_prim::te::BLANK_TEXTURE
                        | aurora_prim::te::TRANSPARENT_TEXTURE
                        | aurora_prim::te::IMG_DEFAULT
                        | MEDIA_TEXTURE
                ));
        if is_builtin_default {
            return Ok((id, None));
        }
        let target_id = crate::world::inventory::actions::original(&self.world.inventory, id).unwrap_or(id);
        if let Some(item) = self.world.inventory.items.get(&target_id).cloned() {
            if self.mcp_bridge.is_inventory_item_reserved(&target_id) {
                return Err(McpError::PermissionDenied(format!(
                    "inventory item '{}' is reserved by an in-flight replacement",
                    item.name
                )));
            }
            if item.asset_type != expected_asset_type {
                return Err(McpError::InvalidParams(format!(
                    "inventory item '{}' is not a {kind_label} (asset_type {})",
                    item.name, item.asset_type
                )));
            }
            self.build
                .check_admit_item(&self.world, target_id, &[idx])
                .map_err(|m| McpError::PermissionDenied(m.to_owned()))?;
            return Ok((item.asset_id, Some(target_id)));
        }
        // Check if the caller passed a raw asset UUID belonging to an admitted item in inventory.
        let matching_items: Vec<Uuid> = self
            .world
            .inventory
            .items
            .values()
            .filter(|it| it.asset_id == id && it.asset_type == expected_asset_type)
            .map(|it| it.id)
            .collect();
        for item_id in matching_items {
            if !self.mcp_bridge.is_inventory_item_reserved(&item_id) && self.build.check_admit_item(&self.world, item_id, &[idx]).is_ok() {
                return Ok((id, Some(item_id)));
            }
        }
        if self.demo || self.world.god_level >= crate::world::inventory::actions::GOD_MAINTENANCE {
            return Ok((id, None));
        }
        Err(McpError::PermissionDenied(format!(
            "{kind_label} UUID '{id}' is not a built-in default or an admitted item in your inventory"
        )))
    }

    /// Resolve an inventory item (or admitted asset UUID) before applying a texture or
    /// material to a prim, enforcing attachment RLVa locks and `BuildTool::admit_item`.
    /// Arbitrary unowned raw asset UUIDs are refused outside built-in defaults, demo, or god mode.
    pub(super) fn resolve_and_admit_prim_asset(
        &mut self,
        idx: usize,
        id: Uuid,
        expected_asset_type: i32,
        kind_label: &str,
    ) -> Result<Uuid, McpError> {
        let (asset_uuid, to_admit) = self.resolve_prim_asset_candidate(idx, id, expected_asset_type, kind_label)?;
        if let Some(item_id) = to_admit {
            self.build
                .admit_item(&mut self.world, item_id, &[idx])
                .map_err(|m| McpError::PermissionDenied(m.to_owned()))?;
        }
        Ok(asset_uuid)
    }

    pub(super) fn handle_mcp_prim_set_gltf_material(
        &mut self,
        local_id: u32,
        face: Option<i32>,
        asset_id: Option<Uuid>,
        clear_override: bool,
        spec: &Value,
    ) -> Result<ViewerResponse, McpError> {
        if self.world.main_region.is_none() {
            return Err(McpError::NotInWorld);
        }
        let (idx, _) = self.resolve_prim_by_local_id(local_id)?;
        self.check_object_modify_permission(idx)?;
        if !self.world.rlva_can_edit(idx) {
            return Err(McpError::PermissionDenied("RLVa prevents editing this object".into()));
        }
        let num_faces = self.build.num_faces(&self.world, idx).max(1);
        let faces_here = num_faces.min(aurora_prim::te::MAX_TES);
        let target_faces: Vec<u8> = match face {
            Some(f) if f < -1 => {
                return Err(McpError::InvalidParams(format!(
                    "face {f} out of range (-1 for all faces or 0..{})",
                    faces_here - 1
                )));
            }
            Some(f) if f >= 0 && (f as usize) < faces_here => vec![f as u8],
            Some(f) if f >= 0 => {
                return Err(McpError::InvalidParams(format!("face {f} out of range (0..{})", faces_here - 1)));
            }
            _ => (0..faces_here as u8).collect(),
        };

        // Parse and validate all scalar/vector/UUID parameters BEFORE resolving
        // or admitting any inventory asset so invalid inputs never consume no-copy items.
        let alpha_mode = spec.get("alpha_mode").and_then(Value::as_str).map(parse_alpha_mode).transpose()?;
        let base_color = json_f32_4(spec.get("base_color_factor"), "base_color_factor")?;
        let emissive = json_f32_3(spec.get("emissive_factor"), "emissive_factor")?;
        let metallic = spec
            .get("metallic_factor")
            .and_then(Value::as_f64)
            .map(|v| (v as f32).clamp(0.0, 1.0));
        let roughness = spec
            .get("roughness_factor")
            .and_then(Value::as_f64)
            .map(|v| (v as f32).clamp(0.0, 1.0));
        let alpha_cutoff = spec.get("alpha_cutoff").and_then(Value::as_f64).map(|v| (v as f32).clamp(0.0, 1.0));
        let double_sided = spec.get("double_sided").and_then(Value::as_bool);

        let raw_tex_slots = [
            spec.get("base_color_texture")
                .map(|v| parse_uuid_value(v, "base_color_texture"))
                .transpose()?,
            spec.get("normal_texture")
                .map(|v| parse_uuid_value(v, "normal_texture"))
                .transpose()?,
            spec.get("metallic_roughness_texture")
                .map(|v| parse_uuid_value(v, "metallic_roughness_texture"))
                .transpose()?,
            spec.get("emissive_texture")
                .map(|v| parse_uuid_value(v, "emissive_texture"))
                .transpose()?,
        ];

        // Preflight-resolve every referenced asset/texture and deduplicate
        // inventory item admissions before admitting any no-copy item.
        let mut items_to_admit: Vec<Uuid> = Vec::new();
        let mut queue_admit = |item_opt: Option<Uuid>| {
            if let Some(item_id) = item_opt
                && !items_to_admit.contains(&item_id)
            {
                items_to_admit.push(item_id);
            }
        };
        let resolved_asset = match asset_id {
            Some(mat) => {
                let (u, item_opt) = self.resolve_prim_asset_candidate(idx, mat, 57, "glTF material")?;
                queue_admit(item_opt);
                Some(u)
            }
            None => None,
        };
        let mut tex_slots: [Option<Uuid>; 4] = [None; 4];
        for (slot_i, raw) in raw_tex_slots.into_iter().enumerate() {
            if let Some(u) = raw {
                let (resolved_u, item_opt) = self.resolve_prim_asset_candidate(idx, u, 0, "texture")?;
                queue_admit(item_opt);
                tex_slots[slot_i] = Some(resolved_u);
            }
        }
        for item_id in items_to_admit {
            self.build
                .admit_item(&mut self.world, item_id, &[idx])
                .map_err(|m| McpError::PermissionDenied(m.to_owned()))?;
        }

        let mut updates = Vec::with_capacity(target_faces.len());
        for f in &target_faces {
            let over = if clear_override {
                None
            } else {
                let mut ov = crate::build::BuildTool::gltf_override(&self.world, idx, *f);
                if let Some(bc) = base_color {
                    ov.base_color_factor = Some(bc);
                }
                if let Some(ec) = emissive {
                    ov.emissive_factor = Some(ec);
                }
                if let Some(m) = metallic {
                    ov.metallic_factor = Some(m);
                }
                if let Some(r) = roughness {
                    ov.roughness_factor = Some(r);
                }
                if let Some(am) = alpha_mode {
                    ov.alpha_mode = Some(am);
                }
                if let Some(ac) = alpha_cutoff {
                    ov.alpha_cutoff = Some(ac);
                }
                if let Some(ds) = double_sided {
                    ov.double_sided = Some(ds);
                }
                for (slot_i, tex) in tex_slots.iter().enumerate() {
                    if let Some(u) = tex {
                        ov.textures[slot_i] = *u;
                    }
                }
                if let Some(arr) = spec.get("transforms").and_then(Value::as_array) {
                    for (slot_i, entry) in arr.iter().take(4).enumerate() {
                        if entry.is_object() {
                            let off = entry.get("offset").and_then(Value::as_array).map(|a| {
                                [
                                    a.first().and_then(Value::as_f64).unwrap_or(0.0) as f32,
                                    a.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32,
                                ]
                            });
                            let sc = entry.get("scale").and_then(Value::as_array).map(|a| {
                                [
                                    a.first().and_then(Value::as_f64).unwrap_or(1.0) as f32,
                                    a.get(1).and_then(Value::as_f64).unwrap_or(1.0) as f32,
                                ]
                            });
                            let rot = entry.get("rotation").and_then(Value::as_f64).map(|v| v as f32);
                            let cur = &ov.transforms[slot_i];
                            ov.transforms[slot_i] = TextureTransform {
                                offset: off.unwrap_or(cur.offset),
                                scale: sc.unwrap_or(cur.scale),
                                rotation: rot.unwrap_or(cur.rotation),
                            };
                        }
                    }
                }
                Some(ov)
            };
            updates.push(GltfUpdate {
                object: idx,
                face: *f,
                asset: resolved_asset,
                over,
            });
        }

        self.build.gltf_update(&mut self.world, updates);
        self.flush_build();
        let ids = crate::world::inventory::asset_ids::AssetIds::of(&self.world);
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "local_id": local_id,
            "faces": target_faces,
            "asset_id": resolved_asset.map(|u| ids.id(u).to_string()),
        })))
    }

    pub(super) fn start_mcp_prim_set_media(
        &mut self,
        local_id: u32,
        face: u8,
        clear: bool,
        spec: Value,
        reply_tx: oneshot::Sender<Result<ViewerResponse, McpError>>,
    ) {
        let Some(handle) = self.world.main_region else {
            let _ = reply_tx.send(Err(McpError::NotInWorld));
            return;
        };
        let (idx, _) = match self.resolve_prim_by_local_id(local_id) {
            Ok(v) => v,
            Err(e) => {
                let _ = reply_tx.send(Err(e));
                return;
            }
        };
        if let Err(e) = self.check_object_modify_permission(idx) {
            let _ = reply_tx.send(Err(e));
            return;
        }
        let Some(obj) = self.world.objects.get(idx) else {
            let _ = reply_tx.send(Err(McpError::InvalidParams(format!("prim {local_id} not found"))));
            return;
        };
        let obj_uuid = obj.full_id;
        let has_existing_media = !obj.media_url.is_empty()
            || obj
                .te
                .as_ref()
                .is_some_and(|te| te.faces.iter().any(|f| f.media_flags & crate::build::materials::MF_HAS_MEDIA != 0));
        if has_existing_media && self.build.object_media(&self.media, &obj_uuid).is_none() {
            self.build.media_get(&self.world, idx);
            self.flush_build();
            self.mcp_bridge.pending_media_edits.push_back(PendingMediaEdit {
                handle,
                local_id,
                object_uuid: obj_uuid,
                face,
                clear,
                spec,
                started: Instant::now(),
                deadline: Duration::from_secs(5),
                reply_tx,
            });
            return;
        }
        let resp = self.handle_mcp_prim_set_media(local_id, face, clear, &spec);
        let _ = reply_tx.send(resp);
    }

    pub(super) fn poll_mcp_prim_set_media(&mut self) {
        let now = Instant::now();
        for p in std::mem::take(&mut self.mcp_bridge.pending_media_edits) {
            let still_matches = self.world.main_region == Some(p.handle)
                && self
                    .world
                    .objects
                    .index_of_uuid(&p.object_uuid)
                    .and_then(|i| self.world.objects.get(i))
                    .is_some_and(|o| o.key.region == p.handle && o.key.local_id == p.local_id);
            if !still_matches {
                let _ = p.reply_tx.send(Err(McpError::InvalidParams(format!(
                    "target prim {} (local_id {}) is no longer present in its original region",
                    p.object_uuid, p.local_id
                ))));
            } else if self.build.object_media(&self.media, &p.object_uuid).is_some() {
                let resp = self.handle_mcp_prim_set_media(p.local_id, p.face, p.clear, &p.spec);
                let _ = p.reply_tx.send(resp);
            } else if now.duration_since(p.started) >= p.deadline {
                let _ = p.reply_tx.send(Err(McpError::Timeout(p.deadline.as_millis() as u64)));
            } else {
                self.mcp_bridge.pending_media_edits.push_back(p);
            }
        }
    }

    pub(super) fn handle_mcp_prim_set_media(
        &mut self,
        local_id: u32,
        face: u8,
        clear: bool,
        spec: &Value,
    ) -> Result<ViewerResponse, McpError> {
        let Some(handle) = self.world.main_region else {
            return Err(McpError::NotInWorld);
        };
        let (idx, _) = self.resolve_prim_by_local_id(local_id)?;
        self.check_object_modify_permission(idx)?;
        if !self.world.rlva_can_edit(idx) {
            return Err(McpError::PermissionDenied("RLVa prevents editing this object".into()));
        }
        let num_faces = self.build.num_faces(&self.world, idx).max(1);
        if (face as usize) >= num_faces {
            return Err(McpError::InvalidParams(format!(
                "face {face} does not exist (0..{})",
                num_faces - 1
            )));
        }
        let obj_uuid = self.world.objects.get(idx).unwrap().full_id;
        let announced = crate::media::entry::media_version(&self.world.objects.get(idx).unwrap().media_url).unwrap_or(0);
        let mut data = self
            .build
            .object_media(&self.media, &obj_uuid)
            .cloned()
            .unwrap_or(crate::media::entry::ObjectMediaData {
                version: 0,
                faces: Vec::new(),
            });
        if data.faces.len() < num_faces {
            data.faces.resize_with(num_faces, || None);
        }

        if clear {
            data.faces[face as usize] = None;
        } else {
            let mut entry = data.faces[face as usize].clone().unwrap_or_default();
            if let Some(u) = spec.get("url").or_else(|| spec.get("current_url")).and_then(Value::as_str) {
                let valid = super::validate_mcp_url(u, &["http://", "https://"], "current_url")?;
                entry.current_url = valid.clone();
                if entry.home_url.is_empty() {
                    entry.home_url = valid;
                }
            }
            if let Some(h) = spec.get("home_url").and_then(Value::as_str) {
                entry.home_url = super::validate_mcp_url(h, &["http://", "https://"], "home_url")?;
            }
            if let Some(v) = spec.get("auto_play").and_then(Value::as_bool) {
                entry.auto_play = v;
            }
            if let Some(v) = spec.get("auto_loop").and_then(Value::as_bool) {
                entry.auto_loop = v;
            }
            if let Some(v) = spec.get("auto_scale").and_then(Value::as_bool) {
                entry.auto_scale = v;
            }
            if let Some(v) = spec.get("auto_zoom").and_then(Value::as_bool) {
                entry.auto_zoom = v;
            }
            if let Some(v) = spec.get("first_click_interact").and_then(Value::as_bool) {
                entry.first_click_interact = v;
            }
            if let Some(v) = spec.get("width_pixels").and_then(Value::as_u64) {
                entry.width_pixels = v.min(2048) as u16;
            }
            if let Some(v) = spec.get("height_pixels").and_then(Value::as_u64) {
                entry.height_pixels = v.min(2048) as u16;
            }
            if let Some(v) = spec.get("controls").and_then(Value::as_u64) {
                entry.controls = v as u8;
            }
            if let Some(v) = spec.get("whitelist_enable").and_then(Value::as_bool) {
                entry.whitelist_enable = v;
            }
            if let Some(arr) = spec.get("whitelist").and_then(Value::as_array) {
                entry.whitelist = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
            }
            data.faces[face as usize] = Some(entry);
        }

        // Update MF_HAS_MEDIA bit on the face's TextureEntry + dispatch ObjectMedia UPDATE.
        if let Some(obj) = self.world.objects.get_mut(idx) {
            let mut te = obj.te.as_deref().cloned().unwrap_or_default();
            if let Some(tf) = te.faces.get_mut(face as usize) {
                if clear {
                    tf.media_flags &= !crate::build::materials::MF_HAS_MEDIA;
                } else {
                    tf.media_flags |= crate::build::materials::MF_HAS_MEDIA;
                }
            }
            let packed = aurora_prim::te::pack_texture_entry(&te, num_faces);
            let media_url = obj.media_url.clone();
            obj.te = Some(Arc::new(te));
            obj.material_dirty = true;
            self.send(NetCommand::Build(BuildCmd::SetTextures {
                handle,
                local_id,
                media_url,
                texture_entry: packed,
            }));
        }

        data.version = data.version.max(announced).saturating_add(1);
        self.build.media_update(&self.world, idx, &data);
        self.build.ui.media_data.insert(obj_uuid, data.clone());
        self.media.set_object_media(obj_uuid, data, self.demo);
        self.flush_build();
        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "local_id": local_id,
            "face": face,
            "cleared": clear,
        })))
    }

    pub(super) fn handle_mcp_prim_set_sculpt(
        &mut self,
        local_id: u32,
        sculpt_texture: Option<Uuid>,
        sculpt_type: Option<&str>,
        invert: Option<bool>,
        mirror: Option<bool>,
        clear_sculpt: bool,
        flexible: Option<Value>,
        light: Option<Value>,
    ) -> Result<ViewerResponse, McpError> {
        let Some(handle) = self.world.main_region else {
            return Err(McpError::NotInWorld);
        };
        let (idx, _) = self.resolve_prim_by_local_id(local_id)?;
        self.check_object_modify_permission(idx)?;
        if !self.world.rlva_can_edit(idx) {
            return Err(McpError::PermissionDenied("RLVa prevents editing this object".into()));
        }

        if clear_sculpt {
            self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                handle,
                local_id,
                param_type: PARAMS_SCULPT,
                in_use: false,
                data: Vec::new(),
            }))?;
            if let Some(o) = self.world.objects.get_mut(idx) {
                o.extra.sculpt = None;
                o.volume.sculpt = None;
                o.shape_dirty = true;
            }
        } else if sculpt_texture.is_some() || sculpt_type.is_some() || invert.is_some() || mirror.is_some() {
            let mut sp = self.world.objects.get(idx).and_then(|o| o.extra.sculpt).unwrap_or(SculptParams {
                texture: Uuid::nil(),
                sculpt_type: 1,
            });
            if let Some(st) = sculpt_type {
                let kind = match st.trim().to_ascii_lowercase().as_str() {
                    "sphere" => 1,
                    "torus" => 2,
                    "plane" => 3,
                    "cylinder" => 4,
                    "mesh" => 5,
                    other => return Err(McpError::InvalidParams(format!("unknown sculpt_type '{other}'"))),
                };
                sp.sculpt_type = (sp.sculpt_type & !0x07) | kind;
            }
            let (expected_asset_type, kind_label) = if (sp.sculpt_type & 0x07) == 5 {
                (49, "mesh")
            } else {
                (0, "texture")
            };
            let resolved_sculpt_texture = sculpt_texture
                .map(|tex| self.resolve_and_admit_prim_asset(idx, tex, expected_asset_type, kind_label))
                .transpose()?;
            if let Some(tex) = resolved_sculpt_texture {
                sp.texture = tex;
            }
            if let Some(inv) = invert {
                if inv {
                    sp.sculpt_type |= LL_SCULPT_FLAG_INVERT;
                } else {
                    sp.sculpt_type &= !LL_SCULPT_FLAG_INVERT;
                }
            }
            if let Some(mir) = mirror {
                if mir {
                    sp.sculpt_type |= LL_SCULPT_FLAG_MIRROR;
                } else {
                    sp.sculpt_type &= !LL_SCULPT_FLAG_MIRROR;
                }
            }
            self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                handle,
                local_id,
                param_type: PARAMS_SCULPT,
                in_use: true,
                data: pack_sculpt(&sp),
            }))?;
            if let Some(o) = self.world.objects.get_mut(idx) {
                o.extra.sculpt = Some(sp);
                o.volume.sculpt = Some(sp);
                o.shape_dirty = true;
            }
        }

        if let Some(flex) = flexible {
            use crate::build::edits::{CLICK_ACTION_SIT, CLICK_ACTION_TOUCH, FLAGS_PHANTOM, FLAGS_TEMPORARY_ON_REZ, FLAGS_USE_PHYSICS};
            let enabled = flex.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let root_idx = crate::build::root_of(&self.world, idx);
            if !enabled {
                if let Some(root_info) = self
                    .world
                    .objects
                    .get(root_idx)
                    .map(|r| (r.key.region, r.key.local_id, r.update_flags & !FLAGS_PHANTOM))
                {
                    let (r_handle, r_local_id, f) = root_info;
                    self.mcp_send(NetCommand::Build(BuildCmd::SetFlags {
                        handle: r_handle,
                        local_id: r_local_id,
                        physics: (f & FLAGS_USE_PHYSICS) != 0,
                        temporary: (f & FLAGS_TEMPORARY_ON_REZ) != 0,
                        phantom: false,
                    }))?;
                    if let Some(root) = self.world.objects.get_mut(root_idx) {
                        root.update_flags = f;
                    }
                }
                self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                    handle,
                    local_id,
                    param_type: PARAMS_FLEXIBLE,
                    in_use: false,
                    data: Vec::new(),
                }))?;
                if let Some(o) = self.world.objects.get_mut(idx) {
                    o.extra.flexible = None;
                }
                let next_vol = self
                    .world
                    .objects
                    .get(idx)
                    .filter(|o| o.volume.path.curve_type == LL_PCODE_PATH_FLEXIBLE)
                    .map(|o| {
                        let mut v = o.volume;
                        v.path.curve_type = LL_PCODE_PATH_LINE;
                        v.constrain();
                        v.sculpt = o.volume.sculpt;
                        v
                    });
                if let Some(v) = next_vol {
                    self.mcp_send(NetCommand::Build(BuildCmd::SetShape {
                        handle,
                        local_ids: vec![local_id],
                        shape: v.to_raw(),
                    }))?;
                    if let Some(o) = self.world.objects.get_mut(idx) {
                        o.volume = v;
                        o.shape_dirty = true;
                    }
                }
            } else {
                let (can_flex, was_sit) = self
                    .world
                    .objects
                    .get(idx)
                    .map(|o| {
                        (
                            !o.volume.is_mesh() && matches!(o.volume.path.curve_type, LL_PCODE_PATH_LINE | LL_PCODE_PATH_FLEXIBLE),
                            o.click_action == CLICK_ACTION_SIT,
                        )
                    })
                    .unwrap_or((false, false));
                if !can_flex {
                    return Err(McpError::InvalidParams(
                        "only line-path prims (not meshes or curved paths) can be made flexible".into(),
                    ));
                }
                let cur = self.world.objects.get(idx).and_then(|o| o.extra.flexible);
                let opt_finite = |obj: &Value, key: &str, default: f32| -> Result<f32, McpError> {
                    match obj.get(key).filter(|v| !v.is_null()) {
                        None => Ok(default),
                        Some(v) => {
                            let f = v
                                .as_f64()
                                .map(|n| n as f32)
                                .filter(|f| f.is_finite())
                                .ok_or_else(|| McpError::InvalidParams(format!("'{key}' must be a finite number")))?;
                            Ok(f)
                        }
                    }
                };
                let fp = FlexibleParams {
                    softness: flex
                        .get("softness")
                        .and_then(Value::as_u64)
                        .unwrap_or(cur.map_or(2, |c| c.softness as u64))
                        .min(u8::MAX as u64) as u8,
                    tension: opt_finite(&flex, "tension", cur.map_or(1.0, |c| c.tension))?,
                    air_friction: opt_finite(&flex, "air_friction", cur.map_or(2.0, |c| c.air_friction))?,
                    gravity: opt_finite(&flex, "gravity", cur.map_or(0.3, |c| c.gravity))?,
                    wind_sensitivity: opt_finite(&flex, "wind_sensitivity", cur.map_or(0.0, |c| c.wind_sensitivity))?,
                    user_force: json_f32_3(flex.get("user_force"), "user_force")?
                        .map(Vec3::from_array)
                        .unwrap_or(cur.map_or(Vec3::ZERO, |c| c.user_force)),
                };
                if was_sit {
                    self.mcp_send(NetCommand::Build(BuildCmd::SetClickAction {
                        handle,
                        local_ids: vec![local_id],
                        action: CLICK_ACTION_TOUCH,
                    }))?;
                    if let Some(o) = self.world.objects.get_mut(idx) {
                        o.set_click_action(CLICK_ACTION_TOUCH);
                    }
                }
                if let Some((r_handle, r_local_id, f)) = self
                    .world
                    .objects
                    .get(root_idx)
                    .map(|r| (r.key.region, r.key.local_id, (r.update_flags & !FLAGS_USE_PHYSICS) | FLAGS_PHANTOM))
                {
                    self.mcp_send(NetCommand::Build(BuildCmd::SetFlags {
                        handle: r_handle,
                        local_id: r_local_id,
                        physics: false,
                        temporary: (f & FLAGS_TEMPORARY_ON_REZ) != 0,
                        phantom: true,
                    }))?;
                    if let Some(root) = self.world.objects.get_mut(root_idx) {
                        root.update_flags = f;
                    }
                }
                self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                    handle,
                    local_id,
                    param_type: PARAMS_FLEXIBLE,
                    in_use: true,
                    data: pack_flexible(&fp),
                }))?;
                if let Some(o) = self.world.objects.get_mut(idx) {
                    o.extra.flexible = Some(fp);
                }
                let next_vol = self.world.objects.get(idx).map(|o| {
                    let mut v = o.volume;
                    v.path.curve_type = LL_PCODE_PATH_FLEXIBLE;
                    v.constrain();
                    v.sculpt = o.volume.sculpt;
                    v
                });
                if let Some(v) = next_vol {
                    self.mcp_send(NetCommand::Build(BuildCmd::SetShape {
                        handle,
                        local_ids: vec![local_id],
                        shape: v.to_raw(),
                    }))?;
                    if let Some(o) = self.world.objects.get_mut(idx) {
                        o.volume = v;
                        o.shape_dirty = true;
                    }
                }
            }
        }

        if let Some(lt) = light {
            let enabled = lt.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if !enabled {
                self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                    handle,
                    local_id,
                    param_type: PARAMS_LIGHT,
                    in_use: false,
                    data: Vec::new(),
                }))?;
                if let Some(o) = self.world.objects.get_mut(idx) {
                    o.extra.light = None;
                }
            } else {
                let cur = self.world.objects.get(idx).and_then(|o| o.extra.light);
                let opt_finite = |obj: &Value, key: &str, default: f32| -> Result<f32, McpError> {
                    match obj.get(key).filter(|v| !v.is_null()) {
                        None => Ok(default),
                        Some(v) => {
                            let f = v
                                .as_f64()
                                .map(|n| n as f32)
                                .filter(|f| f.is_finite())
                                .ok_or_else(|| McpError::InvalidParams(format!("'{key}' must be a finite number")))?;
                            Ok(f)
                        }
                    }
                };
                let lp = LightParams {
                    color: json_f32_4(lt.get("color"), "color")?.unwrap_or(cur.map_or([1.0, 1.0, 1.0, 1.0], |c| c.color)),
                    radius: opt_finite(&lt, "radius", cur.map_or(10.0, |c| c.radius))?,
                    cutoff: opt_finite(&lt, "cutoff", cur.map_or(0.0, |c| c.cutoff))?,
                    falloff: opt_finite(&lt, "falloff", cur.map_or(0.75, |c| c.falloff))?,
                };
                self.mcp_send(NetCommand::Build(BuildCmd::SetExtraParam {
                    handle,
                    local_id,
                    param_type: PARAMS_LIGHT,
                    in_use: true,
                    data: pack_light(&lp),
                }))?;
                if let Some(o) = self.world.objects.get_mut(idx) {
                    o.extra.light = Some(lp);
                }
            }
        }

        Ok(ViewerResponse::Json(json!({
            "ok": true,
            "local_id": local_id,
        })))
    }
}

fn parse_tx_face_i32(v: Option<&Value>) -> Result<Option<i32>, McpError> {
    let Some(val) = v.filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    let n = val
        .as_i64()
        .ok_or_else(|| McpError::InvalidParams("'face' must be an integer (-1 for all faces or 0..=255)".into()))?;
    if !(-1..=255).contains(&n) {
        return Err(McpError::InvalidParams(format!(
            "'face' out of range (expected -1 or 0..=255, got {n})"
        )));
    }
    Ok(Some(n as i32))
}

fn parse_tx_face_u8(v: Option<&Value>) -> Result<u8, McpError> {
    let Some(val) = v.filter(|x| !x.is_null()) else {
        return Ok(0);
    };
    let n = val
        .as_i64()
        .ok_or_else(|| McpError::InvalidParams("'face' must be an integer 0..=255".into()))?;
    u8::try_from(n).map_err(|_| McpError::InvalidParams(format!("'face' out of range (expected 0..=255, got {n})")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_json_f32_vectors_reject_invalid_and_non_finite_components() {
        assert_eq!(
            json_f32_3(Some(&json!([1.0, 2.5, -3.0])), "position").unwrap(),
            Some([1.0, 2.5, -3.0])
        );
        assert_eq!(
            json_f32_4(Some(&json!([0.1, 0.2, 0.3, 1.0])), "color").unwrap(),
            Some([0.1, 0.2, 0.3, 1.0])
        );
        assert!(json_f32_3(Some(&json!([1, "bad", 3])), "position").is_err());
        assert!(json_f32_4(Some(&json!([1, 2, null, 4])), "color").is_err());
        assert!(json_f32_3(Some(&json!([1e308, 0.0, 0.0])), "position").is_err());
        assert!(json_f32_4(Some(&json!([0.0, 0.0, 0.0, 1e308])), "rotation_quat").is_err());
    }

    #[test]
    fn mcp_tx_face_parsers_reject_out_of_range_and_non_integers() {
        assert_eq!(parse_tx_face_i32(None).unwrap(), None);
        assert_eq!(parse_tx_face_i32(Some(&Value::Null)).unwrap(), None);
        assert_eq!(parse_tx_face_i32(Some(&json!(-1))).unwrap(), Some(-1));
        assert_eq!(parse_tx_face_i32(Some(&json!(0))).unwrap(), Some(0));
        assert_eq!(parse_tx_face_i32(Some(&json!(255))).unwrap(), Some(255));
        assert!(parse_tx_face_i32(Some(&json!(-2))).is_err());
        assert!(parse_tx_face_i32(Some(&json!(256))).is_err());
        assert!(parse_tx_face_i32(Some(&json!("0"))).is_err());

        assert_eq!(parse_tx_face_u8(None).unwrap(), 0);
        assert_eq!(parse_tx_face_u8(Some(&Value::Null)).unwrap(), 0);
        assert_eq!(parse_tx_face_u8(Some(&json!(3))).unwrap(), 3);
        assert!(parse_tx_face_u8(Some(&json!(-1))).is_err());
        assert!(parse_tx_face_u8(Some(&json!(256))).is_err());
        assert!(parse_tx_face_u8(Some(&json!(1.5))).is_err());
    }
}
