//! Parser and GPU mesh for Wallpaper Engine puppet models (`.mdl`).
//!
//! Wallpaper Engine stores puppet meshes in a compact binary format.  We only
//! need the rest-pose geometry: positions and texture coordinates.  Bones are
//! ignored (the rest pose is what a scene shows before any animation).
//!
//! Layout (verified against MDLV0016/0017/0019/0023):
//! * `MDLVxxxx` signature at offset 0.
//! * material path (NUL terminated) at offset 24.
//! * a marker `00 <09|0d|0f|11|13|15|17> 00 80 01`, followed by a `u32`
//!   vertex-byte count, then the vertex block.
//! * vertex stride is 52 or 80 bytes: position (3 x f32) at +0, UV (2 x f32)
//!   at `stride - 8`.
//! * the index block follows the vertex block: `u32` byte count, then `u16`
//!   indices.

use anyhow::{bail, Result};
use glow::HasContext;

use super::gl::bytemuck_cast;

#[derive(Debug, Clone, Copy)]
pub struct MeshVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub alpha: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct RawVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub bone_indices: [u32; 4],
    pub bone_weights: [f32; 4],
}

#[derive(Debug, Clone, Copy)]
pub struct BonePose {
    pub tx: f32,
    pub ty: f32,
    pub rz: f32,
    pub sx: f32,
    pub sy: f32,
}

impl Default for BonePose {
    fn default() -> Self {
        Self {
            tx: 0.0,
            ty: 0.0,
            rz: 0.0,
            sx: 1.0,
            sy: 1.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MdlsBone {
    pub parent: i32,
    pub name: String,
    pub rest_local: BonePose,
    pub inv_rest_world: [f32; 6],
}

/// Named attachment point from the `MDAT` block, bound to a skeleton bone
/// with a local 2D transform offset.
#[derive(Debug, Clone)]
pub struct MdlAttachment {
    pub name: String,
    pub bone_idx: usize,
    pub offset: [f32; 6],
}

/// Draw range inside the model's index buffer belonging to one puppet part.
#[derive(Debug, Clone, Copy)]
pub struct MdlSubmesh {
    pub bone_id: u32,
    pub flags: u32,
    pub first_index: usize,
    pub index_count: usize,
}

/// Puppet submesh clipping mask entry binding source mask geometry to a target submesh.
#[derive(Debug, Clone)]
pub struct MdlClipping {
    pub id: u32,
    pub mask_path: String,
    pub invert: bool,
    pub target_submesh: usize,
    pub src_submeshes: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimMode {
    Loop,
    Mirror,
    Single,
}

impl AnimMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AnimMode::Loop => "loop",
            AnimMode::Mirror => "mirror",
            AnimMode::Single => "single",
        }
    }
}

#[derive(Debug, Clone)]
pub struct MdlaAnim {
    pub id: u32,
    pub mode: AnimMode,
    pub fps: f32,
    pub frame_count: usize,
    pub tracks: Vec<Vec<BonePose>>,
    pub alpha_tracks: Vec<Vec<f32>>,
    pub bone_animated: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct PuppetAnimLayer {
    pub scene_idx: usize,
    pub id: Option<i64>,
    pub name: String,
    pub anim_id: Option<u32>,
    pub visible: bool,
    pub rate: f32,
    pub blend: f32,
    pub additive: bool,
    pub playing: bool,
    pub frame: f32,
    pub mirror_reverse: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedMdl {
    pub vertices: Vec<MeshVertex>,
    pub raw_vertices: Vec<RawVertex>,
    pub bones: Vec<MdlsBone>,
    pub attachments: Vec<MdlAttachment>,
    pub base_pose: Vec<BonePose>,
    pub anims: Vec<MdlaAnim>,
    pub submeshes: Vec<MdlSubmesh>,
    pub clippings: Vec<MdlClipping>,
    pub indices: Vec<u16>,
    pub bounds_min: [f32; 2],
    pub bounds_max: [f32; 2],
    pub material: Option<String>,
}

impl ParsedMdl {
    pub fn has_animations(&self) -> bool {
        !self.bones.is_empty() && !self.anims.is_empty()
    }

    /// Index of a bone by name (scene objects reference these with
    /// `attachment`).
    pub fn bone_index(&self, name: &str) -> Option<usize> {
        self.bones.iter().position(|b| b.name == name)
    }

    /// Resolve a scene `attachment` name to `(bone_idx, local_offset)`,
    /// checking explicit `MDAT` entries first and falling back to bone names.
    fn resolve_attachment(&self, name: &str) -> Option<(usize, [f32; 6])> {
        if let Some(att) = self.attachments.iter().find(|a| a.name == name) {
            return Some((att.bone_idx, att.offset));
        }
        self.bone_index(name)
            .map(|idx| (idx, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]))
    }

    /// World matrix of an attachment point in the rest pose (model space,
    /// y-up).  `None` when the model has no matching attachment or bone.
    pub fn attachment_world(&self, name: &str) -> Option<[f32; 6]> {
        let (idx, offset) = self.resolve_attachment(name)?;
        let world = self.rest_world();
        Some(mat2d_mul(world[idx], offset))
    }

    /// World matrix of every bone in the rest pose (model space, y-up), so
    /// attached layers can be placed where their bone is.
    pub fn rest_world(&self) -> Vec<[f32; 6]> {
        let mut world: Vec<[f32; 6]> = Vec::with_capacity(self.bones.len());
        for (i, bone) in self.bones.iter().enumerate() {
            let pose = self.base_pose.get(i).copied().unwrap_or(bone.rest_local);
            let local = mat2d_from_pose(pose);
            let w = if bone.parent >= 0 && (bone.parent as usize) < world.len() {
                mat2d_mul(world[bone.parent as usize], local)
            } else {
                local
            };
            world.push(w);
        }
        world
    }

    /// World matrix of an attachment point at `time`, following the animated
    /// skeleton.  Same space and layout as [`Self::attachment_world`].
    pub fn animated_attachment_world(
        &self,
        time: f32,
        layers: &[PuppetAnimLayer],
        name: &str,
    ) -> Option<[f32; 6]> {
        let (idx, offset) = self.resolve_attachment(name)?;
        let pose = self.evaluate_pose(time, layers);
        let mut world: Vec<[f32; 6]> = Vec::with_capacity(self.bones.len());
        for (i, bone) in self.bones.iter().enumerate() {
            let local = mat2d_from_pose(pose.get(i).copied().unwrap_or(bone.rest_local));
            let w = if bone.parent >= 0 && (bone.parent as usize) < world.len() {
                mat2d_mul(world[bone.parent as usize], local)
            } else {
                local
            };
            world.push(w);
        }
        Some(mat2d_mul(world[idx], offset))
    }

    pub fn find_anim(&self, anim_id: Option<u32>) -> Option<&MdlaAnim> {
        match anim_id {
            Some(id) => self.anims.iter().find(|a| a.id == id),
            None => self.anims.first(),
        }
    }

    pub fn anim_frame_count(&self, anim: &MdlaAnim) -> usize {
        anim.tracks
            .first()
            .map(|t| t.len())
            .unwrap_or(anim.frame_count)
            .max(1)
    }

    /// Advance playback state on visible, playing puppet animation layers.
    pub fn advance_layers(&self, dt: f32, layers: &mut [PuppetAnimLayer]) {
        if dt <= 0.0 {
            return;
        }
        for layer in layers {
            if !layer.visible || !layer.playing || layer.rate == 0.0 {
                continue;
            }
            let Some(anim) = self.find_anim(layer.anim_id) else {
                continue;
            };
            let max_idx = (self.anim_frame_count(anim).saturating_sub(1)) as f32;
            if max_idx <= 0.0 {
                continue;
            }
            let delta = dt * anim.fps * layer.rate;
            match anim.mode {
                AnimMode::Loop => {
                    layer.frame = (layer.frame + delta).rem_euclid(max_idx);
                }
                AnimMode::Single => {
                    let next = layer.frame + delta;
                    if delta >= 0.0 && next >= max_idx {
                        layer.frame = max_idx;
                        layer.playing = false;
                    } else if delta < 0.0 && next <= 0.0 {
                        layer.frame = 0.0;
                        layer.playing = false;
                    } else {
                        layer.frame = next;
                    }
                }
                AnimMode::Mirror => {
                    let period = (2.0 * max_idx).max(1e-4);
                    let phase = if layer.mirror_reverse {
                        period - layer.frame
                    } else {
                        layer.frame
                    };
                    let m = (phase + delta).rem_euclid(period);
                    if m <= max_idx {
                        layer.frame = m;
                        layer.mirror_reverse = false;
                    } else {
                        layer.frame = period - m;
                        layer.mirror_reverse = true;
                    }
                }
            }
        }
    }

    /// Bone poses at `time`, starting from the assembled rest pose and applying
    /// non-additive base layers followed by additive overlay layers.
    pub fn evaluate_pose(&self, time: f32, layers: &[PuppetAnimLayer]) -> Vec<BonePose> {
        let mut pose = self.base_pose.clone();

        if layers.is_empty() {
            // Wallpaper Engine scenes normally list `animationlayers`; when they do
            // not, treat the first clip as an implicit layer so puppets still move.
            if let Some(anim) = self.anims.first() {
                for (b, slot) in pose.iter_mut().enumerate().take(anim.tracks.len()) {
                    let track = &anim.tracks[b];
                    let Some(&first) = track.first() else {
                        continue;
                    };
                    let base = self.base_pose.get(b).copied().unwrap_or(first);
                    if !anim.bone_animated.get(b).copied().unwrap_or(true)
                        && !poses_differ(first, base)
                    {
                        continue;
                    }
                    *slot = sample_track(track, anim.fps, anim.frame_count, anim.mode, time);
                }
            }
            return pose;
        }

        // Pass 1: non-additive base layers lerp toward absolute keyframe pose.
        for layer in layers {
            if layer.additive || !layer.visible || layer.blend <= 0.0001 {
                continue;
            }
            let Some(anim) = self.find_anim(layer.anim_id) else {
                continue;
            };
            let w = layer.blend.clamp(0.0, 1.0);
            for (b, slot) in pose.iter_mut().enumerate().take(anim.tracks.len()) {
                let track = &anim.tracks[b];
                let Some(&first) = track.first() else {
                    continue;
                };
                let base = self.base_pose.get(b).copied().unwrap_or(first);
                if !anim.bone_animated.get(b).copied().unwrap_or(true)
                    && !poses_differ(first, base)
                {
                    continue;
                }
                let kf = sample_track_at_frame(track, layer.frame);
                *slot = BonePose {
                    tx: slot.tx + (kf.tx - slot.tx) * w,
                    ty: slot.ty + (kf.ty - slot.ty) * w,
                    rz: slot.rz + (kf.rz - slot.rz) * w,
                    sx: slot.sx + (kf.sx - slot.sx) * w,
                    sy: slot.sy + (kf.sy - slot.sy) * w,
                };
            }
        }

        // Pass 2: additive overlay layers add `blend * (kf - base)` on top of Pass 1.
        for layer in layers {
            if !layer.additive || !layer.visible || layer.blend <= 0.0001 {
                continue;
            }
            let Some(anim) = self.find_anim(layer.anim_id) else {
                continue;
            };
            for (b, slot) in pose.iter_mut().enumerate().take(anim.tracks.len()) {
                let track = &anim.tracks[b];
                if track.is_empty() {
                    continue;
                }
                let base = self.base_pose.get(b).copied().unwrap_or_default();
                let kf = sample_track_at_frame(track, layer.frame);
                slot.tx += layer.blend * (kf.tx - base.tx);
                slot.ty += layer.blend * (kf.ty - base.ty);
                slot.rz += layer.blend * (kf.rz - base.rz);
                slot.sx += layer.blend * (kf.sx - base.sx);
                slot.sy += layer.blend * (kf.sy - base.sy);
            }
        }

        pose
    }

    /// Per-bone opacity at `time`, evaluated from `MDLA0006` bone alpha tracks.
    pub fn evaluate_bone_alphas(&self, time: f32, layers: &[PuppetAnimLayer]) -> Vec<f32> {
        let mut alphas = vec![1.0f32; self.bones.len()];

        if layers.is_empty() {
            if let Some(anim) = self.anims.first() {
                for (b, slot) in alphas.iter_mut().enumerate().take(anim.alpha_tracks.len()) {
                    let track = &anim.alpha_tracks[b];
                    if !track.is_empty() {
                        *slot = sample_alpha_track(
                            track,
                            anim.fps,
                            anim.frame_count,
                            anim.mode,
                            time,
                        );
                    }
                }
            }
            return alphas;
        }

        for layer in layers {
            if layer.additive || !layer.visible || layer.blend <= 0.0001 {
                continue;
            }
            let Some(anim) = self.find_anim(layer.anim_id) else {
                continue;
            };
            if anim.alpha_tracks.is_empty() {
                continue;
            }
            let w = layer.blend.clamp(0.0, 1.0);
            for (b, slot) in alphas.iter_mut().enumerate().take(anim.alpha_tracks.len()) {
                let track = &anim.alpha_tracks[b];
                if track.is_empty() || !track.iter().any(|&v| (v - 1.0).abs() > 1e-4) {
                    continue;
                }
                let a = sample_alpha_track_at_frame(track, layer.frame);
                *slot += (a - *slot) * w;
            }
        }

        for layer in layers {
            if !layer.additive || !layer.visible || layer.blend <= 0.0001 {
                continue;
            }
            let Some(anim) = self.find_anim(layer.anim_id) else {
                continue;
            };
            if anim.alpha_tracks.is_empty() {
                continue;
            }
            for (b, slot) in alphas.iter_mut().enumerate().take(anim.alpha_tracks.len()) {
                let track = &anim.alpha_tracks[b];
                if track.is_empty() {
                    continue;
                }
                let a = sample_alpha_track_at_frame(track, layer.frame);
                *slot = (*slot + layer.blend * (a - 1.0)).clamp(0.0, 1.0);
            }
        }

        alphas
    }

    pub fn evaluate_vertices(&self, time: f32, layers: &[PuppetAnimLayer]) -> Vec<MeshVertex> {
        if self.bones.is_empty() || self.anims.is_empty() {
            return self.vertices.clone();
        }
        let pose = self.evaluate_pose(time, layers);
        let bone_alphas = self.evaluate_bone_alphas(time, layers);
        skin_vertices(&self.raw_vertices, &self.bones, &pose, &bone_alphas)
    }
}

fn pack_mesh_vertices(vertices: &[MeshVertex]) -> Vec<f32> {
    let mut data = Vec::with_capacity(vertices.len() * 5);
    for v in vertices {
        data.extend_from_slice(&[v.pos[0], v.pos[1], v.uv[0], v.uv[1], v.alpha]);
    }
    data
}

pub struct Mesh {
    pub vao: glow::VertexArray,
    vbo: glow::Buffer,
    #[allow(dead_code)]
    ibo: glow::Buffer,
    pub index_count: i32,
}

impl Mesh {
    pub fn new(gl: &glow::Context, mdl: &ParsedMdl) -> Result<Self> {
        if mdl.vertices.is_empty() || mdl.indices.is_empty() {
            bail!("empty puppet mesh");
        }
        let data = pack_mesh_vertices(&mdl.vertices);
        unsafe {
            let vao = gl.create_vertex_array().map_err(|e| anyhow::anyhow!(e))?;
            let vbo = gl.create_buffer().map_err(|e| anyhow::anyhow!(e))?;
            let ibo = gl.create_buffer().map_err(|e| anyhow::anyhow!(e))?;

            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytemuck_cast(&data), glow::DYNAMIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 20, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 20, 8);
            gl.enable_vertex_attrib_array(2);
            gl.vertex_attrib_pointer_f32(2, 1, glow::FLOAT, false, 20, 16);

            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ibo));
            let index_bytes = std::slice::from_raw_parts(
                mdl.indices.as_ptr() as *const u8,
                mdl.indices.len() * 2,
            );
            gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, index_bytes, glow::STATIC_DRAW);

            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, None);
            Ok(Self {
                vao,
                vbo,
                ibo,
                index_count: mdl.indices.len() as i32,
            })
        }
    }

    pub fn update_vertices(&self, gl: &glow::Context, vertices: &[MeshVertex]) {
        let data = pack_mesh_vertices(vertices);
        unsafe {
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
            gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, bytemuck_cast(&data));
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
    }

    pub fn draw(&self, gl: &glow::Context) {
        unsafe {
            gl.bind_vertex_array(Some(self.vao));
            gl.draw_elements(glow::TRIANGLES, self.index_count, glow::UNSIGNED_SHORT, 0);
            gl.bind_vertex_array(None);
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_buffer(self.vbo);
            gl.delete_buffer(self.ibo);
        }
    }
}

pub fn parse_mdl(bytes: &[u8]) -> Option<ParsedMdl> {
    if bytes.len() < 32 || !bytes.starts_with(b"MDLV") {
        return None;
    }
    let mdl_ver = std::str::from_utf8(bytes.get(4..8)?)
        .ok()
        .and_then(|s| s.parse::<u32>().ok());
    let (material, mat_end) = {
        let start = bytes
            .windows(10)
            .position(|w| w == b"materials/")
            .or_else(|| bytes.windows(9).position(|w| w == b"material/"))?;
        let end = bytes[start..].iter().position(|&b| b == 0)? + start;
        let s = std::str::from_utf8(&bytes[start..end])
            .ok()
            .map(str::to_string);
        (s, end + 1)
    };

    // The material path is followed by padding and a five-byte vertex-block
    // marker `00 <stride-variant> 00 80 01`, then a 32-bit vertex byte count.
    // Older MDLV0013 omits the vertex-format marker (`00 00 00 00` then u32
    // byte count), and unskinned MDLV0016 uses `00 <variant> 00 00 00`.
    let n_off = bytes[mat_end..]
        .windows(5)
        .position(|w| {
            w[0] == 0
                && matches!(w[1], 9 | 13 | 15 | 17 | 19 | 21 | 23)
                && w[2] == 0
                && w[3] == 0x80
                && w[4] == 0x01
        })
        .map(|p| mat_end + p + 5)
        .or_else(|| match mdl_ver {
            Some(v) if v <= 13 => {
                (bytes.get(mat_end..mat_end + 4) == Some(&[0, 0, 0, 0][..])).then_some(mat_end + 4)
            }
            Some(14..=16) => {
                let flags = bytes.get(mat_end + 4..mat_end + 8)?;
                (bytes.get(mat_end..mat_end + 4) == Some(&[0, 0, 0, 0][..])
                    && matches!(flags[0], 9 | 13 | 15 | 17 | 19 | 21 | 23)
                    && flags[2] == 0)
                    .then_some(mat_end + 8)
            }
            _ => None,
        })?;
    let n = u32::from_le_bytes(bytes.get(n_off..n_off + 4)?.try_into().ok()?) as usize;
    let data_start = n_off + 4;
    if n == 0 || data_start + n + 8 > bytes.len() {
        return None;
    }
    let index_bytes = u32::from_le_bytes(
        bytes
            .get(data_start + n..data_start + n + 4)?
            .try_into()
            .ok()?,
    ) as usize;
    let indices_start = data_start + n + 4;
    if index_bytes == 0 || indices_start + index_bytes > bytes.len() {
        return None;
    }
    let index_count = index_bytes / 2;
    let mut indices = Vec::with_capacity(index_count);
    for i in 0..index_count {
        let off = indices_start + i * 2;
        indices.push(u16::from_le_bytes([bytes[off], bytes[off + 1]]));
    }
    let vertex_count = (*indices.iter().max()? as usize) + 1;
    if vertex_count == 0 || n % vertex_count != 0 {
        return None;
    }
    let stride = n / vertex_count;
    if stride < 20 || stride % 4 != 0 {
        return None;
    }

    let mut raw_vertices = Vec::with_capacity(vertex_count);
    for i in 0..vertex_count {
        let base = data_start + i * stride;
        let x = f32::from_le_bytes(bytes.get(base..base + 4)?.try_into().ok()?);
        let y = f32::from_le_bytes(bytes.get(base + 4..base + 8)?.try_into().ok()?);
        let uv_base = base + stride - 8;
        let u = f32::from_le_bytes(bytes.get(uv_base..uv_base + 4)?.try_into().ok()?);
        let v = f32::from_le_bytes(bytes.get(uv_base + 4..uv_base + 8)?.try_into().ok()?);

        let (bone_indices, bone_weights) = if stride == 52 {
            read_skin_attrs(bytes, base + 12)
        } else if stride == 80 {
            read_skin_attrs(bytes, base + 40)
        } else {
            ([0; 4], [1.0, 0.0, 0.0, 0.0])
        };

        raw_vertices.push(RawVertex {
            pos: [x, y],
            uv: [u, v],
            bone_indices,
            bone_weights,
        });
    }

    let search_after = indices_start + index_bytes;
    let mdls_off = bytes
        .get(search_after..)
        .and_then(|s| s.windows(8).position(|w| w.starts_with(b"MDLS000")))
        .map(|p| search_after + p);
    let (submeshes, clippings) = if let Some(mend) = mdls_off {
        parse_submeshes_and_clippings(bytes, search_after, mend, indices.len())
    } else {
        (Vec::new(), Vec::new())
    };
    let (bones, reference_pose, attachments) =
        parse_mdls(bytes, search_after).unwrap_or_default();
    let anims = if !bones.is_empty() {
        parse_mdla(bytes, search_after, bones.len()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let base_pose = compute_base_pose(&bones, reference_pose.as_deref());

    let vertices = if !bones.is_empty() {
        skin_vertices(&raw_vertices, &bones, &base_pose, &[])
    } else {
        raw_vertices
            .iter()
            .map(|rv| MeshVertex {
                pos: rv.pos,
                uv: rv.uv,
                alpha: 1.0,
            })
            .collect()
    };

    let mut bounds_min = [f32::INFINITY; 2];
    let mut bounds_max = [f32::NEG_INFINITY; 2];
    for vtx in &vertices {
        let [x, y] = vtx.pos;
        if x.is_finite() && y.is_finite() {
            bounds_min[0] = bounds_min[0].min(x);
            bounds_min[1] = bounds_min[1].min(y);
            bounds_max[0] = bounds_max[0].max(x);
            bounds_max[1] = bounds_max[1].max(y);
        }
    }
    if !bounds_min[0].is_finite() {
        bounds_min = [0.0, 0.0];
        bounds_max = [0.0, 0.0];
    }

    Some(ParsedMdl {
        vertices,
        raw_vertices,
        bones,
        attachments,
        base_pose,
        anims,
        submeshes,
        clippings,
        indices,
        bounds_min,
        bounds_max,
        material,
    })
}

fn read_skin_attrs(bytes: &[u8], off: usize) -> ([u32; 4], [f32; 4]) {
    let Some(slice) = bytes.get(off..off + 32) else {
        return ([0; 4], [1.0, 0.0, 0.0, 0.0]);
    };
    let mut idx = [0u32; 4];
    let mut w = [0.0f32; 4];
    for k in 0..4 {
        idx[k] = u32::from_le_bytes(slice[k * 4..k * 4 + 4].try_into().unwrap_or([0; 4]));
        w[k] = f32::from_le_bytes(slice[16 + k * 4..20 + k * 4].try_into().unwrap_or([0; 4]));
        if !w[k].is_finite() {
            w[k] = 0.0;
        }
    }
    (idx, w)
}

fn mat2d_from_pose(p: BonePose) -> [f32; 6] {
    let (s, c) = p.rz.sin_cos();
    let sx = if p.sx.is_finite() { p.sx } else { 1.0 };
    let sy = if p.sy.is_finite() { p.sy } else { 1.0 };
    [c * sx, s * sx, -s * sy, c * sy, p.tx, p.ty]
}

fn mat2d_mul(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn mat2d_inv(m: [f32; 6]) -> [f32; 6] {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-8 {
        return [1.0, 0.0, 0.0, 1.0, -m[4], -m[5]];
    }
    let inv = 1.0 / det;
    let i0 = m[3] * inv;
    let i1 = -m[1] * inv;
    let i2 = -m[2] * inv;
    let i3 = m[0] * inv;
    [
        i0,
        i1,
        i2,
        i3,
        -(i0 * m[4] + i2 * m[5]),
        -(i1 * m[4] + i3 * m[5]),
    ]
}

/// Parse optional submesh ranges and clipping-mask records between the index
/// buffer end and `MDLS`.
fn parse_submeshes_and_clippings(
    bytes: &[u8],
    from: usize,
    end: usize,
    total_indices: usize,
) -> (Vec<MdlSubmesh>, Vec<MdlClipping>) {
    let end = end.min(bytes.len());
    let mut pos = from;
    if pos >= end {
        return (Vec::new(), Vec::new());
    }

    let has_alt = bytes[pos];
    pos += 1;
    if has_alt != 0 {
        if pos + 8 > end {
            return (Vec::new(), Vec::new());
        }
        let alt_bytes = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos.checked_add(alt_bytes).is_none_or(|p| p > end) {
            return (Vec::new(), Vec::new());
        }
        pos += alt_bytes;
    }

    if pos >= end {
        return (Vec::new(), Vec::new());
    }
    let has_sub = bytes[pos];
    pos += 1;
    let mut submeshes = Vec::new();
    if has_sub != 0 {
        if pos + 4 > end {
            return (Vec::new(), Vec::new());
        }
        let sub_bytes = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if sub_bytes % 16 != 0 || pos.checked_add(sub_bytes).is_none_or(|p| p > end) {
            return (Vec::new(), Vec::new());
        }
        let sub_count = sub_bytes / 16;
        submeshes.reserve(sub_count);
        for _ in 0..sub_count {
            let rec = &bytes[pos..pos + 16];
            pos += 16;
            let bone_id = u32::from_le_bytes(rec[0..4].try_into().unwrap());
            let flags = u32::from_le_bytes(rec[4..8].try_into().unwrap());
            let first_index = u32::from_le_bytes(rec[8..12].try_into().unwrap()) as usize;
            let index_count = u32::from_le_bytes(rec[12..16].try_into().unwrap()) as usize;
            if first_index.saturating_add(index_count) > total_indices {
                return (Vec::new(), Vec::new());
            }
            submeshes.push(MdlSubmesh {
                bone_id,
                flags,
                first_index,
                index_count,
            });
        }
    }

    if pos + 4 > end {
        return (submeshes, Vec::new());
    }
    let clip_count = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    if clip_count > 256 || submeshes.is_empty() {
        return (submeshes, Vec::new());
    }
    let mut clippings = Vec::with_capacity(clip_count);
    for _ in 0..clip_count {
        if pos + 8 > end {
            return (submeshes, Vec::new());
        }
        let id = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        pos += 8;
        let Some(z) = bytes[pos..end].iter().position(|&b| b == 0) else {
            return (submeshes, Vec::new());
        };
        let mask_path = String::from_utf8_lossy(&bytes[pos..pos + z]).into_owned();
        pos += z + 1;
        if pos + 16 > end {
            return (submeshes, Vec::new());
        }
        let invert = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) != 0;
        let target_submesh = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().unwrap()) as usize;
        let num_src = u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap()) as usize;
        pos += 16;
        if num_src > 512 || pos.checked_add(num_src * 4).is_none_or(|p| p > end) {
            return (submeshes, Vec::new());
        }
        let mut src_submeshes = Vec::with_capacity(num_src);
        for _ in 0..num_src {
            let src = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if src < submeshes.len() {
                src_submeshes.push(src);
            }
        }
        if target_submesh < submeshes.len() && !src_submeshes.is_empty() {
            clippings.push(MdlClipping {
                id,
                mask_path,
                invert,
                target_submesh,
                src_submeshes,
            });
        }
    }

    (submeshes, clippings)
}

fn parse_mdls(
    bytes: &[u8],
    from: usize,
) -> Option<(Vec<MdlsBone>, Option<Vec<BonePose>>, Vec<MdlAttachment>)> {
    let mdls_off = bytes.get(from..)?.windows(8).position(|w| w.starts_with(b"MDLS000"))? + from;
    let mut pos = mdls_off + 9;
    let section_end = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
    let nbones = u32::from_le_bytes(bytes.get(pos + 4..pos + 8)?.try_into().ok()?) as usize;
    pos += 8;
    if nbones == 0 || nbones > 512 {
        return None;
    }

    let mut bones = Vec::with_capacity(nbones);
    let mut world = Vec::with_capacity(nbones);
    for _ in 0..nbones {
        let z = bytes.get(pos..)?.iter().position(|&b| b == 0)?;
        let name = String::from_utf8_lossy(&bytes[pos..pos + z]).into_owned();
        pos += z + 1;
        let _unk = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?);
        let parent = i32::from_le_bytes(bytes.get(pos + 4..pos + 8)?.try_into().ok()?);
        let msize = u32::from_le_bytes(bytes.get(pos + 8..pos + 12)?.try_into().ok()?) as usize;
        pos += 12;
        if msize < 64 || pos + msize > bytes.len() {
            return None;
        }
        let mut m = [0.0f32; 16];
        for k in 0..16 {
            m[k] = f32::from_le_bytes(bytes[pos + k * 4..pos + k * 4 + 4].try_into().ok()?);
        }
        pos += msize;
        let z2 = bytes.get(pos..)?.iter().position(|&b| b == 0)?;
        pos += z2 + 1;

        let rest_local = pose_from_matrix(&m);
        let local_m = [m[0], m[1], m[4], m[5], m[12], m[13]];
        let w_m = if parent >= 0 && (parent as usize) < world.len() {
            mat2d_mul(world[parent as usize], local_m)
        } else {
            local_m
        };
        world.push(w_m);
        bones.push(MdlsBone {
            parent,
            name,
            rest_local,
            inv_rest_world: mat2d_inv(w_m),
        });
    }

    // Some skeletons store a second matrix array after the bone records: the
    // assembled reference pose.  It is the pose the artist intended the mesh to
    // be seen in (the per-bone bind matrices are often an exploded texture-sheet
    // layout).
    let attachments = parse_mdat(bytes, section_end, bones.len());
    let reference = parse_reference_pose(bytes, pos, section_end, mdls_off, nbones);
    Some((bones, reference, attachments))
}

/// Read the attachment table that follows the bone records.
///
/// `MDAT0001\0`, a `u32` end offset, a `u16` entry count, then per entry a
/// `u16` bone index, a NUL-terminated name and a 4x4 matrix whose translation
/// is the attachment point relative to the bone.
fn parse_mdat(bytes: &[u8], from: usize, bone_count: usize) -> Vec<MdlAttachment> {
    let Some(off) = bytes
        .get(from..)
        .and_then(|s| s.windows(8).position(|w| w == b"MDAT0001"))
        .map(|p| p + from)
    else {
        return Vec::new();
    };
    let mut pos = off + 9;
    let Some(header) = bytes.get(pos..pos + 6) else {
        return Vec::new();
    };
    let end = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes([header[4], header[5]]) as usize;
    let limit = end.min(bytes.len());
    pos += 6;
    let mut attachments = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let Some(idx_bytes) = bytes.get(pos..pos + 2) else { break };
        let idx = u16::from_le_bytes([idx_bytes[0], idx_bytes[1]]) as usize;
        pos += 2;
        let Some(z) = bytes.get(pos..limit).and_then(|s| s.iter().position(|&b| b == 0)) else {
            break;
        };
        let name = String::from_utf8_lossy(&bytes[pos..pos + z]).into_owned();
        pos += z + 1;
        let Some(m) = bytes.get(pos..pos + 64) else { break };
        let mut mat = [0.0f32; 16];
        for k in 0..16 {
            mat[k] = f32::from_le_bytes(m[k * 4..k * 4 + 4].try_into().unwrap());
        }
        pos += 64;
        if idx < bone_count && !name.is_empty() {
            attachments.push(MdlAttachment {
                name,
                bone_idx: idx,
                offset: [mat[0], mat[1], mat[4], mat[5], mat[12], mat[13]],
            });
        }
    }
    attachments
}

fn pose_from_matrix(m: &[f32; 16]) -> BonePose {
    BonePose {
        tx: m[12],
        ty: m[13],
        rz: m[1].atan2(m[0]),
        sx: m[0].hypot(m[1]).max(1e-5),
        sy: m[4].hypot(m[5]).max(1e-5),
    }
}

fn parse_reference_pose(
    bytes: &[u8],
    from: usize,
    section_end: usize,
    section_start: usize,
    nbones: usize,
) -> Option<Vec<BonePose>> {
    let end = section_end.min(bytes.len());
    let array_len = nbones.checked_mul(64)?.checked_add(1)?;
    if end < from || end - from < array_len {
        return None;
    }
    let limit = end - array_len;
    let mut start = from.max(section_start + 9);
    while start <= limit {
        if bytes[start] != 1 {
            start += 1;
            continue;
        }
        let mut poses = Vec::with_capacity(nbones);
        let mut ok = true;
        for i in 0..nbones {
            let off = start + 1 + i * 64;
            let Some(slice) = bytes.get(off..off + 64) else {
                ok = false;
                break;
            };
            let mut m = [0.0f32; 16];
            for (k, value) in m.iter_mut().enumerate() {
                *value = f32::from_le_bytes(slice[k * 4..k * 4 + 4].try_into().unwrap());
            }
            if !(0..16).all(|k| m[k].is_finite())
                || (m[15] - 1.0).abs() > 1e-3
                || m[3].abs() > 1e-3
                || m[7].abs() > 1e-3
                || m[11].abs() > 1e-3
            {
                ok = false;
                break;
            }
            poses.push(pose_from_matrix(&m));
        }
        if ok {
            return Some(poses);
        }
        start += 1;
    }
    None
}

/// Attempt to parse `abones` per-bone scalar alpha tracks stored after
/// transform tracks in `MDLA0006`. Returns `None` without advancing the caller's
/// cursor when absent or malformed.
fn try_parse_mdla6_alpha_tracks(
    bytes: &[u8],
    pos: usize,
    abones: usize,
) -> Option<(Vec<Vec<f32>>, usize)> {
    let hdr = bytes.get(pos..pos + 5)?;
    let unk0 = u32::from_le_bytes(hdr[0..4].try_into().ok()?);
    if unk0 != 0 || hdr[4] != 1 {
        return None;
    }
    let mut cur = pos + 5;
    let mut alpha_tracks = Vec::with_capacity(abones);
    for _ in 0..abones {
        let thdr = bytes.get(cur..cur + 8)?;
        let bbytes = u32::from_le_bytes(thdr[4..8].try_into().ok()?) as usize;
        cur += 8;
        if bbytes == 0 || bbytes % 4 != 0 || bbytes > 400_004 || cur + bbytes > bytes.len() {
            return None;
        }
        let nframes = bbytes / 4;
        let mut vals = Vec::with_capacity(nframes);
        for f in 0..nframes {
            let foff = cur + f * 4;
            let v = f32::from_le_bytes(bytes[foff..foff + 4].try_into().ok()?);
            if !v.is_finite() {
                return None;
            }
            vals.push(v);
        }
        cur += bbytes;
        alpha_tracks.push(vals);
    }
    Some((alpha_tracks, cur))
}

fn parse_mdla(bytes: &[u8], from: usize, expected_bones: usize) -> Option<Vec<MdlaAnim>> {
    let mdla_off = bytes.get(from..)?.windows(8).position(|w| w.starts_with(b"MDLA000"))? + from;
    let is_mdla6 = bytes.get(mdla_off..mdla_off + 8) == Some(b"MDLA0006");
    let mut p = mdla_off + 17;
    let mut anims = Vec::new();

    while p < bytes.len() {
        let mut best: Option<(usize, AnimMode, usize)> = None;
        for (pat, mode) in [
            (&b"loop\0"[..], AnimMode::Loop),
            (&b"mirror\0"[..], AnimMode::Mirror),
            (&b"single\0"[..], AnimMode::Single),
        ] {
            let mut search = p;
            while let Some(rel) = bytes.get(search..)?.windows(pat.len()).position(|w| w == pat) {
                let idx = search + rel;
                let after = idx + pat.len();
                if let Some(hdr) = bytes.get(after..after + 16) {
                    let fps = f32::from_le_bytes(hdr[0..4].try_into().unwrap());
                    let fcount = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
                    let abones = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
                    if abones >= expected_bones
                        && abones <= expected_bones + 64
                        && fps.is_finite()
                        && fps > 0.0
                        && fps <= 240.0
                        && fcount > 0
                        && fcount <= 100_000
                    {
                        if best.map_or(true, |(b_idx, _, _)| idx < b_idx) {
                            best = Some((idx, mode, pat.len()));
                        }
                        break;
                    }
                }
                search = idx + 1;
            }
        }
        let Some((idx, mode, pat_len)) = best else {
            break;
        };

        // `anim_id` is stored 8 bytes before `name\0`, which immediately precedes `mode\0`.
        let name_end = idx.saturating_sub(1);
        let name_start = bytes[p..name_end]
            .iter()
            .rposition(|&b| b == 0)
            .map(|r| p + r + 1)
            .unwrap_or(p);
        let id = if name_start >= 8 {
            u32::from_le_bytes(bytes[name_start - 8..name_start - 4].try_into().unwrap_or([0; 4]))
        } else {
            0
        };

        let mut pos = idx + pat_len;
        let hdr = bytes.get(pos..pos + 16)?;
        let fps = f32::from_le_bytes(hdr[0..4].try_into().ok()?);
        let frame_count = u32::from_le_bytes(hdr[4..8].try_into().ok()?) as usize;
        let abones = u32::from_le_bytes(hdr[12..16].try_into().ok()?) as usize;
        pos += 16;

        let mut tracks = Vec::with_capacity(abones);
        let mut ok = true;
        for _ in 0..abones {
            let Some(thdr) = bytes.get(pos..pos + 8) else {
                ok = false;
                break;
            };
            let bbytes = u32::from_le_bytes(thdr[4..8].try_into().unwrap()) as usize;
            pos += 8;
            if pos + bbytes > bytes.len() {
                ok = false;
                break;
            }
            let nframes = bbytes / 36;
            let mut frames = Vec::with_capacity(nframes);
            for f in 0..nframes {
                let foff = pos + f * 36;
                let tx = f32::from_le_bytes(bytes[foff..foff + 4].try_into().unwrap());
                let ty = f32::from_le_bytes(bytes[foff + 4..foff + 8].try_into().unwrap());
                let rz = f32::from_le_bytes(bytes[foff + 20..foff + 24].try_into().unwrap());
                let sx = f32::from_le_bytes(bytes[foff + 24..foff + 28].try_into().unwrap());
                let sy = f32::from_le_bytes(bytes[foff + 28..foff + 32].try_into().unwrap());
                frames.push(BonePose { tx, ty, rz, sx, sy });
            }
            pos += bbytes;
            tracks.push(frames);
        }
        if !ok {
            break;
        }
        let alpha_tracks = if is_mdla6 {
            if let Some((atracks, next_pos)) = try_parse_mdla6_alpha_tracks(bytes, pos, abones) {
                pos = next_pos;
                atracks
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let bone_animated = tracks
            .iter()
            .map(|track| {
                let Some(&f0) = track.first() else {
                    return false;
                };
                track.iter().skip(1).any(|&f| poses_differ_eps(f, f0, 1e-5))
            })
            .collect();
        anims.push(MdlaAnim {
            id,
            mode,
            fps,
            frame_count,
            tracks,
            alpha_tracks,
            bone_animated,
        });
        p = pos;
    }
    Some(anims)
}

fn poses_differ_eps(a: BonePose, b: BonePose, eps: f32) -> bool {
    (a.tx - b.tx).abs() > eps
        || (a.ty - b.ty).abs() > eps
        || (a.rz - b.rz).abs() > eps
        || (a.sx - b.sx).abs() > eps
        || (a.sy - b.sy).abs() > eps
}

fn poses_differ(a: BonePose, b: BonePose) -> bool {
    poses_differ_eps(a, b, 1e-4)
}

fn compute_base_pose(bones: &[MdlsBone], reference: Option<&[BonePose]>) -> Vec<BonePose> {
    (0..bones.len())
        .map(|b| reference.and_then(|r| r.get(b)).copied().unwrap_or(bones[b].rest_local))
        .collect()
}

fn anim_frame_at_time(
    track_len: usize,
    fps: f32,
    frame_count: usize,
    mode: AnimMode,
    time: f32,
) -> Option<f32> {
    if track_len <= 1 || frame_count <= 1 {
        return None;
    }
    let max_idx = (track_len - 1) as f32;
    let raw_f = (time.max(0.0) * fps).max(0.0);
    let f = match mode {
        AnimMode::Loop => raw_f.rem_euclid(max_idx.max(1.0)),
        AnimMode::Mirror => {
            let period = 2.0 * max_idx.max(1.0);
            let m = raw_f.rem_euclid(period);
            if m <= max_idx { m } else { period - m }
        }
        AnimMode::Single => raw_f.min(max_idx),
    };
    Some(f)
}

fn sample_track_at_frame(track: &[BonePose], frame: f32) -> BonePose {
    if track.is_empty() {
        return BonePose::default();
    }
    if track.len() == 1 {
        return track[0];
    }
    let max_idx = (track.len() - 1) as f32;
    let f = frame.clamp(0.0, max_idx);
    let i0 = (f.floor() as usize).min(track.len() - 1);
    let i1 = (i0 + 1).min(track.len() - 1);
    let frac = f - (i0 as f32);
    let a = track[i0];
    let b = track[i1];
    BonePose {
        tx: a.tx + (b.tx - a.tx) * frac,
        ty: a.ty + (b.ty - a.ty) * frac,
        rz: a.rz + (b.rz - a.rz) * frac,
        sx: a.sx + (b.sx - a.sx) * frac,
        sy: a.sy + (b.sy - a.sy) * frac,
    }
}

fn sample_track(
    track: &[BonePose],
    fps: f32,
    frame_count: usize,
    mode: AnimMode,
    time: f32,
) -> BonePose {
    let Some(f) = anim_frame_at_time(track.len(), fps, frame_count, mode, time) else {
        return track.first().copied().unwrap_or_default();
    };
    sample_track_at_frame(track, f)
}

fn sample_alpha_track_at_frame(track: &[f32], frame: f32) -> f32 {
    if track.is_empty() {
        return 1.0;
    }
    if track.len() == 1 {
        return track[0];
    }
    let max_idx = (track.len() - 1) as f32;
    let f = frame.clamp(0.0, max_idx);
    let i0 = (f.floor() as usize).min(track.len() - 1);
    let i1 = (i0 + 1).min(track.len() - 1);
    let frac = f - (i0 as f32);
    track[i0] + (track[i1] - track[i0]) * frac
}

fn sample_alpha_track(
    track: &[f32],
    fps: f32,
    frame_count: usize,
    mode: AnimMode,
    time: f32,
) -> f32 {
    let Some(f) = anim_frame_at_time(track.len(), fps, frame_count, mode, time) else {
        return track.first().copied().unwrap_or(1.0);
    };
    sample_alpha_track_at_frame(track, f)
}

fn skin_vertices(
    raw: &[RawVertex],
    bones: &[MdlsBone],
    poses: &[BonePose],
    bone_alphas: &[f32],
) -> Vec<MeshVertex> {
    let nbones = bones.len();
    let mut pose_world = vec![[1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0]; nbones];
    let mut skin_mats = vec![[1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0]; nbones];
    for i in 0..nbones {
        let local = mat2d_from_pose(poses[i]);
        let parent = bones[i].parent;
        let w = if parent >= 0 && (parent as usize) < i {
            mat2d_mul(pose_world[parent as usize], local)
        } else {
            local
        };
        pose_world[i] = w;
        skin_mats[i] = mat2d_mul(w, bones[i].inv_rest_world);
    }

    let mut out = Vec::with_capacity(raw.len());
    for rv in raw {
        let [px, py] = rv.pos;
        let mut sx = 0.0f32;
        let mut sy = 0.0f32;
        let mut alpha_sum = 0.0f32;
        let mut wsum = 0.0f32;
        for k in 0..4 {
            let w = rv.bone_weights[k];
            let bi = rv.bone_indices[k] as usize;
            if w > 0.0 && bi < nbones {
                let m = skin_mats[bi];
                sx += w * (m[0] * px + m[2] * py + m[4]);
                sy += w * (m[1] * px + m[3] * py + m[5]);
                alpha_sum += w * bone_alphas.get(bi).copied().unwrap_or(1.0);
                wsum += w;
            }
        }
        let pos = if wsum > 1e-5 {
            [sx / wsum, sy / wsum]
        } else if !skin_mats.is_empty() {
            let m = skin_mats[0];
            [m[0] * px + m[2] * py + m[4], m[1] * px + m[3] * py + m[5]]
        } else {
            [px, py]
        };
        let alpha = if wsum > 1e-5 {
            (alpha_sum / wsum).clamp(0.0, 1.0)
        } else if !bone_alphas.is_empty() {
            bone_alphas[0].clamp(0.0, 1.0)
        } else {
            1.0
        };
        out.push(MeshVertex {
            pos,
            uv: rv.uv,
            alpha,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bone(tx: f32, ty: f32) -> BonePose {
        BonePose {
            tx,
            ty,
            rz: 0.0,
            sx: 1.0,
            sy: 1.0,
        }
    }

    fn test_mdl() -> ParsedMdl {
        // 2 bones resting at (100, 0) and (50, 0).
        // Clip 1 (id 1): bone 0 moves 100 -> 110, bone 1 stays at 50 (not animated).
        // Clip 2 (id 2): bone 0 moves 100 -> 120, bone 1 stays at 50 (override clip).
        // Clip 3 (id 3): bone 0 moves 100 -> 102, bone 1 moves 50 -> 55 (additive clip).
        let bones = vec![
            MdlsBone {
                parent: -1,
                name: "b0".into(),
                rest_local: bone(100.0, 0.0),
                inv_rest_world: [1.0, 0.0, 0.0, 1.0, -100.0, 0.0],
            },
            MdlsBone {
                parent: -1,
                name: "b1".into(),
                rest_local: bone(50.0, 0.0),
                inv_rest_world: [1.0, 0.0, 0.0, 1.0, -50.0, 0.0],
            },
        ];
        let base_pose = vec![bone(100.0, 0.0), bone(50.0, 0.0)];
        let anims = vec![
            MdlaAnim {
                id: 1,
                mode: AnimMode::Loop,
                fps: 10.0,
                frame_count: 11,
                tracks: vec![
                    vec![bone(100.0, 0.0), bone(110.0, 0.0)],
                    vec![bone(50.0, 0.0), bone(50.0, 0.0)],
                ],
                alpha_tracks: Vec::new(),
                bone_animated: vec![true, false],
            },
            MdlaAnim {
                id: 2,
                mode: AnimMode::Single,
                fps: 10.0,
                frame_count: 11,
                tracks: vec![
                    vec![bone(100.0, 0.0), bone(120.0, 0.0)],
                    vec![bone(50.0, 0.0), bone(50.0, 0.0)],
                ],
                alpha_tracks: Vec::new(),
                bone_animated: vec![true, false],
            },
            MdlaAnim {
                id: 3,
                mode: AnimMode::Mirror,
                fps: 10.0,
                frame_count: 11,
                tracks: vec![
                    vec![bone(100.0, 0.0), bone(102.0, 0.0)],
                    vec![bone(50.0, 0.0), bone(55.0, 0.0)],
                ],
                alpha_tracks: Vec::new(),
                bone_animated: vec![true, true],
            },
        ];
        ParsedMdl {
            vertices: Vec::new(),
            raw_vertices: Vec::new(),
            bones,
            attachments: Vec::new(),
            base_pose,
            anims,
            submeshes: Vec::new(),
            clippings: Vec::new(),
            indices: Vec::new(),
            bounds_min: [0.0; 2],
            bounds_max: [0.0; 2],
            material: None,
        }
    }

    #[test]
    fn non_additive_overrides_and_additive_adds() {
        let mdl = test_mdl();
        let layers = vec![
            PuppetAnimLayer {
                scene_idx: 0,
                id: Some(10),
                name: "base1".into(),
                anim_id: Some(1),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 1.0, // clip 1 frame 1 -> +10 on bone 0
                mirror_reverse: false,
            },
            PuppetAnimLayer {
                scene_idx: 1,
                id: Some(11),
                name: "base2".into(),
                anim_id: Some(2),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 1.0, // clip 2 frame 1 -> overrides bone 0 to 100 + 20 = 120 (NOT 130)
                mirror_reverse: false,
            },
            PuppetAnimLayer {
                scene_idx: 2,
                id: Some(12),
                name: "add".into(),
                anim_id: Some(3),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: true,
                playing: true,
                frame: 1.0, // clip 3 additive -> +2 on bone 0 (122), +5 on bone 1 (55)
                mirror_reverse: false,
            },
        ];
        let pose = mdl.evaluate_pose(0.0, &layers);
        assert!((pose[0].tx - 122.0).abs() < 1e-4, "bone 0 = {}", pose[0].tx);
        assert!((pose[1].tx - 55.0).abs() < 1e-4, "bone 1 = {}", pose[1].tx);
    }

    #[test]
    fn advance_layers_handles_visibility_pause_rate_phase_and_modes() {
        let mut mdl = test_mdl();
        // Make each track 11 frames long so max_idx = 10.
        for a in &mut mdl.anims {
            a.tracks[0] = (0..=10).map(|i| bone(i as f32, 0.0)).collect();
        }
        let mut layers = vec![
            PuppetAnimLayer {
                scene_idx: 0,
                id: None,
                name: "loop_hidden".into(),
                anim_id: Some(1),
                visible: false,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 3.0, // preserved phase offset
                mirror_reverse: false,
            },
            PuppetAnimLayer {
                scene_idx: 1,
                id: None,
                name: "single_half".into(),
                anim_id: Some(2),
                visible: true,
                rate: 0.5,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 5.0,
                mirror_reverse: false,
            },
            PuppetAnimLayer {
                scene_idx: 2,
                id: None,
                name: "mirror".into(),
                anim_id: Some(3),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 0.0,
                mirror_reverse: false,
            },
        ];

        // dt = 1.2s at 10 fps -> 12 frames at rate 1.0.
        mdl.advance_layers(1.2, &mut layers);
        // Hidden layer did not advance (frame stays 3.0).
        assert!((layers[0].frame - 3.0).abs() < 1e-5);
        // Single at rate 0.5: 5.0 + 12*0.5 = 11.0 -> clamped to 10.0 and stopped.
        assert!((layers[1].frame - 10.0).abs() < 1e-4);
        assert!(!layers[1].playing);
        // Mirror at rate 1.0: 0 + 12 mod 20 = 12 -> 20 - 12 = 8.0 in reverse.
        assert!((layers[2].frame - 8.0).abs() < 1e-4);
        assert!(layers[2].mirror_reverse);
    }

    #[test]
    fn multiple_mdat_attachments_on_same_bone_are_preserved() {
        let mut mdl = test_mdl();
        mdl.attachments = vec![
            MdlAttachment {
                name: "左".into(),
                bone_idx: 1,
                offset: [1.0, 0.0, 0.0, 1.0, -849.0, 1302.0],
            },
            MdlAttachment {
                name: "右".into(),
                bone_idx: 1,
                offset: [1.0, 0.0, 0.0, 1.0, 956.0, 1315.0],
            },
        ];
        let left = mdl.attachment_world("左").expect("left attachment");
        let right = mdl.attachment_world("右").expect("right attachment");
        assert!((left[4] - (50.0 - 849.0)).abs() < 1e-4);
        assert!((left[5] - 1302.0).abs() < 1e-4);
        assert!((right[4] - (50.0 + 956.0)).abs() < 1e-4);
        assert!((right[5] - 1315.0).abs() < 1e-4);

        let anim_layer = PuppetAnimLayer {
            scene_idx: 0,
            id: None,
            name: "move_b1".into(),
            anim_id: Some(3),
            visible: true,
            rate: 1.0,
            blend: 1.0,
            additive: false,
            playing: true,
            frame: 1.0, // b1 at 55.0
            mirror_reverse: false,
        };
        let anim_left = mdl
            .animated_attachment_world(0.0, &[anim_layer], "左")
            .expect("animated left attachment");
        assert!((anim_left[4] - (55.0 - 849.0)).abs() < 1e-4);
    }

    #[test]
    fn additive_intro_clip_does_not_shift_base_pose_or_overshoot() {
        let mut mdl = test_mdl();
        // Additive intro starts 500px below rest (100 -> -400 at frame 0) and ends at rest (100).
        mdl.anims[0] = MdlaAnim {
            id: 404,
            mode: AnimMode::Single,
            fps: 10.0,
            frame_count: 2,
            tracks: vec![
                vec![bone(100.0, -500.0), bone(100.0, 0.0)],
                vec![bone(50.0, 0.0), bone(50.0, 0.0)],
            ],
            alpha_tracks: Vec::new(),
            bone_animated: vec![true, false],
        };
        mdl.base_pose = compute_base_pose(&mdl.bones, None);
        assert!((mdl.base_pose[0].ty - 0.0).abs() < 1e-4);

        let mut layer = PuppetAnimLayer {
            scene_idx: 0,
            id: None,
            name: "intro".into(),
            anim_id: Some(404),
            visible: true,
            rate: 1.0,
            blend: 1.0,
            additive: true,
            playing: true,
            frame: 0.0,
            mirror_reverse: false,
        };
        let p0 = mdl.evaluate_pose(0.0, &[layer.clone()]);
        assert!((p0[0].ty - (-500.0)).abs() < 1e-4, "frame 0 ty = {}", p0[0].ty);
        layer.frame = 1.0;
        let p1 = mdl.evaluate_pose(0.0, &[layer]);
        assert!((p1[0].ty - 0.0).abs() < 1e-4, "final frame should rest at 0, got {}", p1[0].ty);
    }

    #[test]
    fn exploded_sheet_static_offset_assembles_under_non_additive_layer() {
        let mut mdl = test_mdl();
        // Layer 1 has bone 1 static at 200 (different from rest 50) -> must assemble it.
        // Layer 2 has bone 1 static at rest 50 -> must not overwrite Layer 1.
        mdl.anims[0].tracks[1] = vec![bone(200.0, 0.0), bone(200.0, 0.0)];
        mdl.anims[0].bone_animated[1] = false;
        let layers = vec![
            PuppetAnimLayer {
                scene_idx: 0,
                id: None,
                name: "assemble".into(),
                anim_id: Some(1),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 0.0,
                mirror_reverse: false,
            },
            PuppetAnimLayer {
                scene_idx: 1,
                id: None,
                name: "other".into(),
                anim_id: Some(2),
                visible: true,
                rate: 1.0,
                blend: 1.0,
                additive: false,
                playing: true,
                frame: 0.0,
                mirror_reverse: false,
            },
        ];
        let pose = mdl.evaluate_pose(0.0, &layers);
        assert!((pose[1].tx - 200.0).abs() < 1e-4, "bone 1 = {}", pose[1].tx);
    }

    #[test]
    fn zero_scale_bone_stays_collapsed_and_bone_alpha_skins_vertices() {
        let m = mat2d_from_pose(BonePose {
            tx: 10.0,
            ty: 20.0,
            rz: 0.0,
            sx: 0.0,
            sy: 0.0,
        });
        assert!(m[0].abs() < 1e-6 && m[3].abs() < 1e-6, "zero scale must stay 0: {m:?}");

        let mut mdl = test_mdl();
        mdl.raw_vertices = vec![RawVertex {
            pos: [100.0, 0.0],
            uv: [0.5, 0.5],
            bone_indices: [0, 0, 0, 0],
            bone_weights: [1.0, 0.0, 0.0, 0.0],
        }];
        mdl.anims[0].alpha_tracks = vec![vec![1.0, 0.0], vec![1.0, 1.0]];
        let layer = PuppetAnimLayer {
            scene_idx: 0,
            id: None,
            name: "blink".into(),
            anim_id: Some(1),
            visible: true,
            rate: 1.0,
            blend: 1.0,
            additive: false,
            playing: true,
            frame: 1.0,
            mirror_reverse: false,
        };
        let verts = mdl.evaluate_vertices(0.0, &[layer]);
        assert!(verts[0].alpha.abs() < 1e-4, "expected vertex alpha 0, got {}", verts[0].alpha);
    }

    #[test]
    fn synthetic_submesh_clipping_and_mdla6_alpha_tracks_parse() {
        // Synthetic post-index submesh + clipping block ending right before MDLS.
        let mut buf = Vec::new();
        buf.push(0); // has_alt = 0
        buf.push(1); // has_sub = 1
        buf.extend_from_slice(&(32u32).to_le_bytes()); // 2 submeshes
        for (bid, first, count) in [(0u32, 0u32, 3u32), (1u32, 3u32, 3u32)] {
            buf.extend_from_slice(&bid.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&first.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
        }
        buf.extend_from_slice(&1u32.to_le_bytes()); // clip_count = 1
        buf.extend_from_slice(&42u32.to_le_bytes()); // id
        buf.extend_from_slice(&0u32.to_le_bytes()); // unk1
        buf.extend_from_slice(b"masks/clip_test\0");
        buf.extend_from_slice(&0u32.to_le_bytes()); // invert = false
        buf.extend_from_slice(&1u32.to_le_bytes()); // mode
        buf.extend_from_slice(&1u32.to_le_bytes()); // target_submesh = 1
        buf.extend_from_slice(&1u32.to_le_bytes()); // num_src = 1
        buf.extend_from_slice(&0u32.to_le_bytes()); // src = 0
        let mdls_off = buf.len();
        buf.extend_from_slice(b"MDLS0004\0");

        let (subs, clips) = parse_submeshes_and_clippings(&buf, 0, mdls_off, 6);
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[1].first_index, 3);
        assert_eq!(clips.len(), 1);
        assert_eq!(clips[0].mask_path, "masks/clip_test");
        assert_eq!(clips[0].target_submesh, 1);
        assert_eq!(clips[0].src_submeshes, vec![0]);

        // Synthetic MDLA0006 block with 1 bone, 2 frames, and an alpha track (1.0 -> 0.0).
        let mut abuf = Vec::new();
        abuf.extend_from_slice(b"MDLA0006\0");
        abuf.extend_from_slice(&0u32.to_le_bytes()); // end_off
        abuf.extend_from_slice(&1u32.to_le_bytes()); // num_anims
        abuf.extend_from_slice(&99u32.to_le_bytes()); // id
        abuf.extend_from_slice(&0u32.to_le_bytes()); // unk
        abuf.extend_from_slice(b"blink\0single\0");
        abuf.extend_from_slice(&30.0f32.to_le_bytes()); // fps
        abuf.extend_from_slice(&1u32.to_le_bytes()); // frame_count
        abuf.extend_from_slice(&0u32.to_le_bytes()); // unk
        abuf.extend_from_slice(&1u32.to_le_bytes()); // abones = 1
        abuf.extend_from_slice(&0u32.to_le_bytes());
        abuf.extend_from_slice(&72u32.to_le_bytes()); // 2 frames * 36 bytes
        for f in 0..2 {
            abuf.extend_from_slice(&(f as f32).to_le_bytes()); // tx
            abuf.extend_from_slice(&[0u8; 20]); // ty, tz, rx, ry, rz
            abuf.extend_from_slice(&1.0f32.to_le_bytes()); // sx
            abuf.extend_from_slice(&1.0f32.to_le_bytes()); // sy
            abuf.extend_from_slice(&1.0f32.to_le_bytes()); // sz
        }
        abuf.extend_from_slice(&0u32.to_le_bytes()); // unk0
        abuf.push(1); // has_alpha
        abuf.extend_from_slice(&0u32.to_le_bytes());
        abuf.extend_from_slice(&8u32.to_le_bytes()); // 2 floats
        abuf.extend_from_slice(&1.0f32.to_le_bytes());
        abuf.extend_from_slice(&0.0f32.to_le_bytes());

        let parsed_anims = parse_mdla(&abuf, 0, 1).expect("mdla6 parsed");
        assert_eq!(parsed_anims.len(), 1);
        assert_eq!(parsed_anims[0].alpha_tracks, vec![vec![1.0, 0.0]]);
    }
}
