use anyhow::{bail, Context, Result};
use rayon::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::BTreeMap;
use std::collections::{BTreeSet, HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use super::model::{self, AlphaClass, LodMaterial, LodModel, LodPrimitive};
use super::placements::Placement;
use super::primitives::{self, PrimitivePlacement, TextureSource};
use crate::scene::TexTransform;

#[cfg(not(target_arch = "wasm32"))]
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_cached(
    client: &crate::catalyst::CatalystClient,
    cache_dir: Option<&Path>,
    hash: &str,
) -> Result<Vec<u8>> {
    let cache_path = cache_dir.map(|dir| dir.join(&*crate::naming::fs_safe_component(hash)));
    if let Some(path) = &cache_path {
        // A cached file is used only when it is the content its name says; otherwise it is a
        // miss and the verified fetch below replaces it.
        if let Some(bytes) = std::fs::read(path)
            .ok()
            .filter(|bytes| crate::content_hash::verify_hash(bytes, hash))
        {
            client.record_cache_hit(bytes.len());
            return Ok(bytes);
        }
    }
    let bytes = client
        .fetch_content(hash)
        .with_context(|| format!("fetch content {hash}"))?;
    if let (Some(dir), Some(path)) = (cache_dir, cache_path) {
        if !client.uses_content_cache(dir) {
            let _ = std::fs::create_dir_all(dir);
            let tmp = dir.join(format!(
                ".{}.{}.{}",
                crate::naming::fs_safe_component(hash),
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }
    Ok(bytes)
}

/// `fetch_cached` for an absolute URL (off-catalyst primitive textures): the cache key
/// is a digest of the URL, since there is no content hash to address it by.
#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_cached_url(
    client: &crate::catalyst::CatalystClient,
    cache_dir: Option<&Path>,
    url: &str,
) -> Result<Vec<u8>> {
    if !url
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        anyhow::bail!("texture URL must use https: {url}");
    }
    let key = format!("url_{}", &crate::hashes::sha256_hex(url.as_bytes())[..32]);
    let cache_path = cache_dir.map(|dir| dir.join(&key));
    if let Some(path) = &cache_path {
        if let Ok(bytes) = std::fs::read(path) {
            client.record_cache_hit(bytes.len());
            return Ok(bytes);
        }
    }
    let bytes = client
        .fetch_url(url)
        .with_context(|| format!("fetch texture {url}"))?;
    if let (Some(dir), Some(path)) = (cache_dir, cache_path) {
        let _ = std::fs::create_dir_all(dir);
        let tmp = dir.join(format!(
            ".{key}.{}.{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
    Ok(bytes)
}

/// Resolves a primitive texture through the content cache (scene files) or a plain
/// URL fetch (external hosts).
#[cfg(not(target_arch = "wasm32"))]
pub fn fetch_texture_cached(
    client: &crate::catalyst::CatalystClient,
    cache_dir: Option<&Path>,
    source: &TextureSource,
) -> Result<Vec<u8>> {
    match source {
        TextureSource::Hash(hash) => fetch_cached(client, cache_dir, hash),
        TextureSource::Url(url) => fetch_cached_url(client, cache_dir, url),
    }
}

pub fn sanitize_glb_json_padding(bytes: &mut [u8]) {
    if bytes.len() < 12 || &bytes[0..4] != b"glTF" {
        return;
    }
    let rd = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let clen = rd(bytes, pos) as usize;
        let ctype = rd(bytes, pos + 4);
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(clen).filter(|&e| e <= bytes.len()) else {
            return;
        };
        if ctype == 0x4E4F_534A {
            let data_end = repair_short_json_chunk(bytes, pos, data_end);
            let mut i = data_end;
            while i > data_start && bytes[i - 1] == 0 {
                bytes[i - 1] = b' ';
                i -= 1;
            }
            return;
        }
        pos = data_end;
    }
}

/// Some old exporters wrote a JSON chunk length (and the header's total length) a few
/// bytes short, cutting the JSON mid-token (the builder's `FloorBaseGrass_01.glb`, 8
/// bytes short). When the header's total length is short too, the declared JSON end is
/// not followed by a BIN chunk header, and a BIN chunk a few words later runs exactly to
/// the end of the file, the JSON chunk really ends there: rewrite both lengths and
/// return the corrected JSON end. The declared JSON must fail to parse and the corrected
/// one must parse; anything less certain leaves the bytes alone.
fn repair_short_json_chunk(bytes: &mut [u8], json_pos: usize, data_end: usize) -> usize {
    const BIN: u32 = 0x004E_4942;
    const MAX_SHORT: usize = 64;
    let rd = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let is_bin_at = |b: &[u8], at: usize| {
        at + 8 <= b.len()
            && rd(b, at + 4) == BIN
            && (at + 8).checked_add(rd(b, at) as usize) == Some(b.len())
    };
    // A file whose header length is right is well-formed as far as we can tell (it may
    // carry another chunk before BIN); only a file short in both places is repaired.
    if data_end == bytes.len() || is_bin_at(bytes, data_end) || rd(bytes, 8) as usize == bytes.len()
    {
        return data_end;
    }
    let json_start = json_pos + 8;
    let parses = |json: &[u8]| {
        let end = json
            .iter()
            .rposition(|&c| c != 0 && c != b' ')
            .map_or(0, |i| i + 1);
        serde_json::from_slice::<serde::de::IgnoredAny>(&json[..end]).is_ok()
    };
    if parses(&bytes[json_start..data_end]) {
        return data_end;
    }
    for short in (4..=MAX_SHORT).step_by(4) {
        let at = data_end + short;
        if is_bin_at(bytes, at) && parses(&bytes[json_start..at]) {
            let json_len = (at - json_pos - 8) as u32;
            bytes[json_pos..json_pos + 4].copy_from_slice(&json_len.to_le_bytes());
            let total = bytes.len() as u32;
            bytes[8..12].copy_from_slice(&total.to_le_bytes());
            return at;
        }
    }
    data_end
}

/// Whether a content fetch failed because the content does not exist (a catalyst 404,
/// after every fallback: `CatalystClient::get`'s `"404 {url}"`; or a CID the local store
/// lacks) rather than transiently. Kept here rather than in `catalyst`, which wasm does not
/// build. Missing
/// content fails the same way on every retry, so callers treat it like a file the
/// deployment does not list.
fn is_missing_content(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let s = cause.to_string();
        s.starts_with("404 ") || s.starts_with("local content store has no CID")
    })
}

pub(crate) fn resolve_placement_hash(
    p: &Placement,
    by_file: &HashMap<String, String>,
) -> Result<String> {
    if let Some(h) = &p.glb_hash {
        return Ok(h.clone());
    }
    if let Some(f) = &p.glb_file {
        if let Some(h) = by_file.get(&f.to_lowercase()) {
            return Ok(h.clone());
        }
        bail!("placement src {f:?} not in entity content map");
    }
    bail!("placement has neither glb_hash nor glb_file");
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MatKey {
    base_color: [u64; 4],
    class: AlphaClass,
    cutoff: u64,
    double_sided: bool,
    image: Option<usize>,
    emissive: [u64; 3],
    emissive_image: Option<usize>,
    metallic: u64,
    roughness: u64,
    mr_image: Option<usize>,
    normal_image: Option<usize>,
    emissive_strength: u64,
}

struct Prepared {
    scene: crate::scene::Scene,
    mats: Vec<usize>,
    bakes: Vec<Option<TexTransform>>,
    fallback: Option<usize>,
    name: String,
}

#[derive(Default)]
struct Counters {
    kept: usize,
    dropped_collider: usize,
    skipped_skin: usize,
    skipped_zero_scale: usize,
    primitives_placed: usize,
    primitives_zero_scale: usize,
    primitive_textures_failed: usize,
}

fn unique_name(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut n = 1usize;
    loop {
        let cand = format!("{base}_{n}");
        if used.insert(cand.clone()) {
            return cand;
        }
        n += 1;
    }
}

fn intern_material(
    key: MatKey,
    name: &str,
    mat_by_key: &mut HashMap<MatKey, usize>,
    used_names: &mut HashSet<String>,
    model: &mut LodModel,
) -> usize {
    if let Some(&i) = mat_by_key.get(&key) {
        return i;
    }
    let i = model.materials.len();
    model.materials.push(LodMaterial {
        name: unique_name(name, used_names),
        class: key.class,
        base_color: key.base_color.map(f64::from_bits),
        cutoff: f64::from_bits(key.cutoff),
        image: key.image,
        double_sided: key.double_sided,
        emissive: key.emissive.map(f64::from_bits),
        emissive_image: key.emissive_image,
        metallic: f64::from_bits(key.metallic),
        roughness: f64::from_bits(key.roughness),
        mr_image: key.mr_image,
        normal_image: key.normal_image,
        emissive_strength: f64::from_bits(key.emissive_strength),
    });
    mat_by_key.insert(key, i);
    i
}

fn default_mat_key() -> MatKey {
    MatKey {
        base_color: [1f64.to_bits(); 4],
        class: AlphaClass::Opaque,
        cutoff: 0.5f64.to_bits(),
        double_sided: false,
        image: None,
        emissive: [0f64.to_bits(); 3],
        emissive_image: None,
        metallic: 0f64.to_bits(),
        roughness: 1f64.to_bits(),
        mr_image: None,
        normal_image: None,
        emissive_strength: 1f64.to_bits(),
    }
}

fn subtree_prim_count(scene: &crate::scene::Scene, idx: usize) -> usize {
    if idx >= scene.nodes.len() {
        return 0;
    }
    let node = &scene.nodes[idx];
    let mut n = node.primitives.len();
    for &c in &node.children {
        n += subtree_prim_count(scene, c);
    }
    n
}

fn walk_instance(
    prep: &Prepared,
    idx: usize,
    parent: &[f64; 16],
    model: &mut LodModel,
    counters: &mut Counters,
) {
    let scene = &prep.scene;
    if idx >= scene.nodes.len() {
        return;
    }
    let node = &scene.nodes[idx];
    if node.is_collider || node.name_is_collider {
        counters.dropped_collider += subtree_prim_count(scene, idx);
        return;
    }
    let local = model::mat4_from_trs(node.translation, node.rotation, node.scale);
    let world = model::mat4_mul(parent, &local);
    let det = model::det3(&world);
    let nmat = model::inv_transpose3(&world);
    for prim in &node.primitives {
        if prim.positions.is_empty() || prim.indices.len() < 3 {
            continue;
        }
        if prim.skin_index.is_some() || prim.joints.is_some() {
            counters.skipped_skin += 1;
            continue;
        }
        let mut positions = Vec::with_capacity(prim.positions.len());
        for p in &prim.positions {
            let w = model::mul_point(&world, *p);
            positions.push([(-w[0]) as f32, w[1] as f32, w[2] as f32]);
        }
        let mut normals = Vec::with_capacity(prim.normals.len());
        for n in &prim.normals {
            let v = match &nmat {
                Some(m) => model::mul_normal(m, *n),
                None => *n,
            };
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            let v = if len > 1e-12 {
                [v[0] / len, v[1] / len, v[2] / len]
            } else {
                v
            };
            normals.push([(-v[0]) as f32, v[1] as f32, v[2] as f32]);
        }
        if normals.len() != positions.len() {
            normals.resize(positions.len(), [0.0, 0.0, 1.0]);
        }
        let bake = prim
            .material_index
            .and_then(|mi| prep.bakes.get(mi))
            .and_then(|b| *b);
        let mut uvs: Vec<[f32; 2]> = match prim.uvs.as_ref() {
            Some(uv) => uv
                .iter()
                .map(|u| {
                    let b = match &bake {
                        Some(x) => [
                            u[0] * x.scale[0] + x.offset[0],
                            u[1] * x.scale[1] + x.offset[1],
                        ],
                        None => [u[0], u[1]],
                    };
                    [b[0] as f32, (1.0 - b[1]) as f32]
                })
                .collect(),
            None => vec![[0.0, 0.0]; positions.len()],
        };
        if uvs.len() != positions.len() {
            uvs.resize(positions.len(), [0.0, 0.0]);
        }
        let mut indices = Vec::with_capacity(prim.indices.len());
        for tri in prim.indices.chunks_exact(3) {
            if det >= 0.0 {
                indices.extend_from_slice(&[tri[0], tri[2], tri[1]]);
            } else {
                indices.extend_from_slice(&[tri[0], tri[1], tri[2]]);
            }
        }
        let material = match prim.material_index {
            Some(mi) if mi < prep.mats.len() => prep.mats[mi],
            _ => prep.fallback.expect("fallback material interned"),
        };
        counters.kept += 1;
        model.primitives.push(LodPrimitive {
            positions,
            normals,
            uvs,
            indices,
            material,
            ..Default::default()
        });
    }
    for &c in &node.children {
        walk_instance(prep, c, &world, model, counters);
    }
}

fn effective_metallic(m: &crate::scene::Material, scene: &crate::scene::Scene) -> f64 {
    let tex_mean = m
        .metallic_roughness_image
        .and_then(|tr| scene.images.get(tr.image))
        .and_then(|img| img.as_ref())
        .map(|img| {
            let raw = img.as_raw();
            if raw.is_empty() {
                return 1.0;
            }
            let sum: u64 = raw.chunks_exact(4).map(|px| px[2] as u64).sum();
            sum as f64 / (raw.len() / 4) as f64 / 255.0
        })
        .unwrap_or(1.0);
    (m.metallic * tex_mean).clamp(0.0, 1.0)
}

fn mr_texture_usable(m: &crate::scene::Material) -> bool {
    if m.metallic_roughness_image.is_none() || m.base_color_image.is_none() {
        return false;
    }
    let uvc = |slot: &str| m.tex_uv_channels.get(slot).copied().unwrap_or(0);
    if uvc("_BaseMap") != 0 || uvc("_MetallicGlossMap") != 0 {
        return false;
    }
    let xf = |slot: &str| m.tex_transforms.get(slot).copied();
    xf("_MetallicGlossMap") == xf("_BaseMap")
}

fn scene_needs_fallback(scene: &crate::scene::Scene) -> bool {
    scene.nodes.iter().any(|n| {
        n.primitives.iter().any(|p| {
            !p.positions.is_empty()
                && p.indices.len() >= 3
                && p.skin_index.is_none()
                && p.joints.is_none()
                && !matches!(p.material_index, Some(mi) if mi < scene.materials.len())
        })
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub fn assemble(
    client: &crate::catalyst::CatalystClient,
    scene: &crate::catalyst::Scene,
    placements: &[Placement],
    primitives: &[PrimitivePlacement],
    level: u32,
    cache_dir: Option<&Path>,
    lane: model::MatLane,
) -> Result<LodModel> {
    assemble_recording(
        client, scene, placements, primitives, level, cache_dir, lane,
    )
    .map(|(model, _)| model)
}

/// [`assemble`], also returning every deployment file the assembly read, as
/// `file -> hash` with the file name lower-cased.
///
/// This is the set of files a rebuild would be a function of beyond the placements
/// themselves: the glTFs, their `.bin` buffers and their textures. The descriptor names
/// only the glTF hashes, so a texture re-uploaded under the same name changes the bundle
/// without changing the descriptor; a reuse check needs this list to see that.
///
/// When several deployment files share one hash, every name is recorded, so the check
/// stays conservative whichever name the glTF resolved through.
#[cfg(not(target_arch = "wasm32"))]
pub fn assemble_recording(
    client: &crate::catalyst::CatalystClient,
    scene: &crate::catalyst::Scene,
    placements: &[Placement],
    primitives: &[PrimitivePlacement],
    level: u32,
    cache_dir: Option<&Path>,
    lane: model::MatLane,
) -> Result<(LodModel, BTreeMap<String, String>)> {
    let by_file = scene.content_by_file();
    let mut file_by_hash: HashMap<&str, &str> = HashMap::new();
    for c in &scene.content {
        file_by_hash
            .entry(c.hash.as_str())
            .or_insert(c.file.as_str());
    }
    let fetch = |hash: &str| fetch_cached(client, cache_dir, hash);
    let fetch_texture = |source: &TextureSource| fetch_texture_cached(client, cache_dir, source);
    let (model, fetched) = assemble_from_recording(
        &format!("{}_{}", scene.entity_id.to_lowercase(), level),
        &by_file,
        &file_by_hash,
        placements,
        primitives,
        &fetch,
        &fetch_texture,
        lane,
    )?;
    Ok((model, dependencies_from_hashes(scene, &fetched)))
}

/// Every `file -> hash` pair of the deployment whose hash is in `fetched`, file names
/// lower-cased like [`crate::catalyst::Scene::content_by_file`] spells them.
#[cfg(not(target_arch = "wasm32"))]
pub fn dependencies_from_hashes(
    scene: &crate::catalyst::Scene,
    fetched: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    scene
        .content
        .iter()
        .filter(|c| fetched.contains(&c.hash))
        .map(|c| (c.file.to_lowercase(), c.hash.clone()))
        .collect()
}

/// Assembles the GLB `placements` and the SDK `primitives` into one Unity-space model.
/// `fetch` resolves a content hash; `fetch_texture` a primitive material texture (hash or
/// URL). A texture that cannot be fetched or decoded degrades that primitive to its
/// colour; a GLB that cannot be fetched or parsed fails the assembly.
#[allow(clippy::too_many_arguments)]
pub fn assemble_from(
    root_name: &str,
    by_file: &HashMap<String, String>,
    file_by_hash: &HashMap<&str, &str>,
    placements: &[Placement],
    primitives: &[PrimitivePlacement],
    fetch: &(dyn Fn(&str) -> Result<Vec<u8>> + Sync),
    fetch_texture: &(dyn Fn(&TextureSource) -> Result<Vec<u8>> + Sync),
    lane: model::MatLane,
) -> Result<LodModel> {
    assemble_from_recording(
        root_name,
        by_file,
        file_by_hash,
        placements,
        primitives,
        fetch,
        fetch_texture,
        lane,
    )
    .map(|(model, _)| model)
}

/// [`assemble_from`], also returning every content hash it asked `fetch` (or a hash-sourced
/// `fetch_texture`) for, whether or not the fetch succeeded. URL textures are not content
/// and are not recorded.
#[allow(clippy::too_many_arguments)]
pub fn assemble_from_recording(
    root_name: &str,
    by_file: &HashMap<String, String>,
    file_by_hash: &HashMap<&str, &str>,
    placements: &[Placement],
    primitives: &[PrimitivePlacement],
    fetch: &(dyn Fn(&str) -> Result<Vec<u8>> + Sync),
    fetch_texture: &(dyn Fn(&TextureSource) -> Result<Vec<u8>> + Sync),
    lane: model::MatLane,
) -> Result<(LodModel, BTreeSet<String>)> {
    let fetched: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let record = |hash: &str| {
        if let Ok(mut set) = fetched.lock() {
            set.insert(hash.to_string());
        }
    };
    let recording_fetch = |hash: &str| -> Result<Vec<u8>> {
        record(hash);
        fetch(hash)
    };
    let recording_fetch_texture = |source: &TextureSource| -> Result<Vec<u8>> {
        if let TextureSource::Hash(hash) = source {
            record(hash);
        }
        fetch_texture(source)
    };
    let fetch = &recording_fetch;
    let fetch_texture = &recording_fetch_texture;
    if placements.is_empty() && primitives.is_empty() {
        bail!("assemble: no placements");
    }

    let mut placed: Vec<(usize, &Placement, String)> = Vec::with_capacity(placements.len());
    let mut unresolved: Vec<String> = Vec::new();
    for (i, p) in placements.iter().enumerate() {
        match resolve_placement_hash(p, by_file) {
            Ok(h) => placed.push((i, p, h)),
            Err(e) => unresolved.push(format!("placement {i}: {e}")),
        }
    }
    if placed.is_empty() && primitives.is_empty() {
        bail!(
            "assemble: all {} placement(s) unresolvable:\n{}",
            unresolved.len(),
            unresolved.join("\n")
        );
    }
    for u in &unresolved {
        eprintln!("assemble: skipping unresolvable {u}");
    }

    let mut uniq: Vec<String> = Vec::new();
    {
        let mut seen: HashMap<&str, ()> = HashMap::new();
        for (_, _, h) in &placed {
            if seen.insert(h.as_str(), ()).is_none() {
                uniq.push(h.clone());
            }
        }
    }

    // Outer error: the fetch failed (transient, fatal). Inner error: the deployed
    // bytes do not decode (deterministic; skipped like an unresolvable placement,
    // as the Explorer renders nothing for that entity either).
    #[allow(clippy::type_complexity)]
    let parsed: Vec<(String, Result<Result<(crate::scene::Scene, String)>>)> = uniq
        .par_iter()
        .map(|hash| {
            let r = (|| -> Result<Result<(crate::scene::Scene, String)>> {
                let mut bytes = fetch(hash)?;
                sanitize_glb_json_padding(&mut bytes);
                let src_name = file_by_hash
                    .get(hash.as_str())
                    .map(|f| f.to_string())
                    .unwrap_or_else(|| hash.clone());
                let ext = if src_name.to_lowercase().ends_with(".gltf") {
                    ".gltf"
                } else {
                    ".glb"
                };
                // A dependency the deployment does not list, or one the catalyst does not
                // have (404, absent CID), is the asset's own fault and resolves to nothing,
                // as before: a missing texture is dropped, a missing buffer makes the asset
                // undecodable. Any other fetch failure is transient and stays fatal, rather
                // than surfacing as an undecodable asset.
                let dep_fetch_err: std::sync::Mutex<Option<anyhow::Error>> =
                    std::sync::Mutex::new(None);
                let resolve_fn = |uri: &str| -> Option<Vec<u8>> {
                    let h = crate::naming::uri_content_hash(uri, &src_name, by_file)?;
                    match fetch(h) {
                        Ok(b) => Some(b),
                        Err(e) if is_missing_content(&e) => None,
                        Err(e) => {
                            if let Ok(mut slot) = dep_fetch_err.lock() {
                                slot.get_or_insert(
                                    e.context(format!("fetch {uri:?} for {src_name}")),
                                );
                            }
                            None
                        }
                    }
                };
                let parsed = crate::gltf::parse(&bytes, ext, Some(&resolve_fn), false, true)
                    .with_context(|| format!("parse {src_name}"));
                if let Some(e) = dep_fetch_err.into_inner().ok().flatten() {
                    return Err(e);
                }
                Ok(parsed.map(|parsed| (parsed, src_name)))
            })();
            (hash.clone(), r)
        })
        .collect();

    let mut model = LodModel {
        root_name: root_name.to_string(),
        ..Default::default()
    };
    let mut image_by_hash: HashMap<String, usize> = HashMap::new();
    let mut mat_by_key: HashMap<MatKey, usize> = HashMap::new();
    let mut used_names: HashSet<String> = HashSet::new();
    let mut prepared: HashMap<String, Prepared> = HashMap::new();
    let mut fetch_errs: Vec<String> = Vec::new();
    let mut undecodable: Vec<String> = Vec::new();

    for (hash, r) in parsed {
        let (mut src, name) = match r {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                undecodable.push(format!("{hash}: {e:#}"));
                continue;
            }
            Err(e) => {
                fetch_errs.push(format!("{hash}: {e:#}"));
                continue;
            }
        };
        let mut image_slot: Vec<Option<Option<usize>>> = vec![None; src.images.len()];
        let mut mats = Vec::with_capacity(src.materials.len());
        let mut bakes = Vec::with_capacity(src.materials.len());
        for m in &src.materials {
            let mut intern = |tr: Option<crate::scene::TexRef>| match tr {
                Some(tr) if tr.image < src.images.len() => {
                    if image_slot[tr.image].is_none() {
                        image_slot[tr.image] = Some(model::intern_image(
                            &src,
                            tr.image,
                            &mut image_by_hash,
                            &mut model,
                        ));
                    }
                    image_slot[tr.image].unwrap()
                }
                _ => None,
            };
            let image = intern(m.base_color_image);
            let mut key = default_mat_key();
            if lane.fidelity {
                if mr_texture_usable(m) {
                    key.metallic = m.metallic.to_bits();
                    key.roughness = m.roughness.to_bits();
                    key.mr_image = intern(m.metallic_roughness_image);
                } else {
                    key.metallic = effective_metallic(m, &src).to_bits();
                    key.roughness = m.roughness.to_bits();
                }
            }
            let (eff, emissive, emissive_image) = if lane.raw_materials {
                let eimg = if m.emissive != [0.0; 3] {
                    intern(m.emissive_image)
                } else {
                    None
                };
                key.metallic = m.metallic.to_bits();
                key.roughness = m.roughness.to_bits();
                key.mr_image = intern(m.metallic_roughness_image);
                key.normal_image = intern(m.normal_image);
                key.emissive_strength = m.emissive_strength.to_bits();
                (m.base_color, m.emissive, eimg)
            } else if lane.emissive_channel {
                let e = model::scaled_emissive(m);
                let eimg = if e != [0.0; 3] {
                    intern(m.emissive_image)
                } else {
                    None
                };
                (m.base_color, e, eimg)
            } else {
                (
                    model::fold_emissive(m.base_color, m.emissive),
                    [0.0; 3],
                    None,
                )
            };
            key.base_color = eff.map(f64::to_bits);
            key.class = AlphaClass::for_material(&m.alpha_mode, m.uses_transmission);
            key.cutoff = m.alpha_cutoff.to_bits();
            key.double_sided = m.double_sided;
            key.image = image;
            key.emissive = emissive.map(f64::to_bits);
            key.emissive_image = emissive_image;
            mats.push(intern_material(
                key,
                &m.name,
                &mut mat_by_key,
                &mut used_names,
                &mut model,
            ));
            bakes.push(m.tex_transforms.get("_BaseMap").copied());
        }
        let fallback = if scene_needs_fallback(&src) {
            Some(intern_material(
                default_mat_key(),
                "default",
                &mut mat_by_key,
                &mut used_names,
                &mut model,
            ))
        } else {
            None
        };
        src.images = Vec::new();
        src.image_bytes = Vec::new();
        prepared.insert(
            hash,
            Prepared {
                scene: src,
                mats,
                bakes,
                fallback,
                name,
            },
        );
    }
    if !fetch_errs.is_empty() {
        bail!(
            "assemble: {} asset(s) failed to fetch:\n{}",
            fetch_errs.len(),
            fetch_errs.join("\n")
        );
    }
    if prepared.is_empty() && primitives.is_empty() {
        bail!(
            "assemble: all {} asset(s) failed to parse:\n{}",
            undecodable.len(),
            undecodable.join("\n")
        );
    }
    for u in &undecodable {
        eprintln!("assemble: skipping undecodable asset {u}");
    }

    let mut counters = Counters::default();
    for &(pi, p, ref hash) in &placed {
        let Some(prep) = prepared.get(hash.as_str()) else {
            continue;
        };
        if p.scale.contains(&0.0) {
            let n: usize = prep
                .scene
                .root_nodes
                .iter()
                .map(|&r| subtree_prim_count(&prep.scene, r))
                .sum();
            counters.skipped_zero_scale += n;
            model.log.push(format!(
                "placement {pi} {hash} ({}): skipped zero scale {:?} prims={n}",
                prep.name, p.scale
            ));
            continue;
        }
        let parent = model::mat4_from_trs(p.position, p.rotation, p.scale);
        let prims_before = model.primitives.len();
        let tris_before = model.total_tris();
        for &r in &prep.scene.root_nodes {
            walk_instance(prep, r, &parent, &mut model, &mut counters);
        }
        model.log.push(format!(
            "placement {pi} {hash} ({}): prims={} tris={}",
            prep.name,
            model.primitives.len() - prims_before,
            model.total_tris() - tris_before
        ));
    }
    for u in &unresolved {
        model.log.push(format!("skipped unresolvable {u}"));
    }
    for u in &undecodable {
        model.log.push(format!("skipped undecodable asset {u}"));
    }
    place_primitives(
        primitives,
        fetch_texture,
        &mut model,
        &mut image_by_hash,
        &mut mat_by_key,
        &mut used_names,
        &mut counters,
    );
    model.log.push(format!(
        "summary: instances={} unique_glbs={} prims_kept={} prims_collider_dropped={} prims_skinned_skipped={} prims_zero_scale_skipped={} primitives={} primitives_zero_scale_skipped={} primitive_textures_failed={}",
        placed.len(),
        uniq.len(),
        counters.kept,
        counters.dropped_collider,
        counters.skipped_skin,
        counters.skipped_zero_scale,
        counters.primitives_placed,
        counters.primitives_zero_scale,
        counters.primitive_textures_failed
    ));
    let fetched = fetched.into_inner().unwrap_or_default();
    Ok((model, fetched))
}

/// Appends the SDK primitives to `model`. Each one is the explorer's Unity-space mesh
/// under the entity's world TRS, pushed through the same export conversion as a GLB
/// instance (`walk_instance`): X negated, winding reversed under a positive determinant,
/// V flipped. Geometry is built once per distinct spec and materials are interned
/// through the same key as GLB materials, so identical primitives merge downstream.
fn place_primitives(
    primitives: &[PrimitivePlacement],
    fetch_texture: &(dyn Fn(&TextureSource) -> Result<Vec<u8>> + Sync),
    model: &mut LodModel,
    image_by_hash: &mut HashMap<String, usize>,
    mat_by_key: &mut HashMap<MatKey, usize>,
    used_names: &mut HashSet<String>,
    counters: &mut Counters,
) {
    let mut geometries: HashMap<String, primitives::PrimitiveGeometry> = HashMap::new();
    let mut textures: HashMap<TextureSource, Option<usize>> = HashMap::new();
    for (pi, p) in primitives.iter().enumerate() {
        let shape = p.spec.shape.name();
        // A plane is flat in local Z (every vertex has z = 0), so a zero Z scale leaves
        // it unchanged and the Explorer draws it. Treat that axis as 1: positions are
        // identical and the normal matrix stays invertible.
        let is_plane = matches!(p.spec.shape, primitives::PrimitiveShape::Plane);
        let scale = if is_plane && p.scale[2] == 0.0 {
            [p.scale[0], p.scale[1], 1.0]
        } else {
            p.scale
        };
        if scale.contains(&0.0) {
            counters.primitives_zero_scale += 1;
            model.log.push(format!(
                "primitive {pi} {shape}: skipped zero scale {:?}",
                p.scale
            ));
            continue;
        }
        let image = match &p.material.texture {
            Some(tex) => *textures.entry(tex.source.clone()).or_insert_with(|| {
                let interned = fetch_texture(&tex.source)
                    .map_err(|e| format!("{e:#}"))
                    .and_then(|bytes| {
                        model::intern_image_bytes(bytes, image_by_hash, model)
                            .ok_or_else(|| "undecodable image".to_string())
                    });
                match interned {
                    Ok(i) => Some(i),
                    Err(e) => {
                        counters.primitive_textures_failed += 1;
                        let name = match &tex.source {
                            TextureSource::Hash(h) => h.clone(),
                            TextureSource::Url(u) => u.clone(),
                        };
                        model
                            .log
                            .push(format!("primitive texture {name}: {e}; using colour only"));
                        None
                    }
                }
            }),
            None => None,
        };
        let mut key = default_mat_key();
        key.base_color = p.material.color.map(f64::to_bits);
        key.class = p.material.class;
        key.cutoff = p.material.cutoff.to_bits();
        key.image = image;
        let material = intern_material(
            key,
            &format!("primitive_{shape}"),
            mat_by_key,
            used_names,
            model,
        );

        let geometry = geometries
            .entry(p.spec.cache_key())
            .or_insert_with(|| primitives::build_geometry(&p.spec));
        let world = model::mat4_from_trs(p.position, p.rotation, scale);
        let det = model::det3(&world);
        let nmat = model::inv_transpose3(&world);
        let positions: Vec<[f32; 3]> = geometry
            .positions
            .iter()
            .map(|v| {
                let w = model::mul_point(&world, *v);
                [(-w[0]) as f32, w[1] as f32, w[2] as f32]
            })
            .collect();
        let normals: Vec<[f32; 3]> = geometry
            .normals
            .iter()
            .map(|n| {
                let v = match &nmat {
                    Some(m) => model::mul_normal(m, *n),
                    None => *n,
                };
                let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                let v = if len > 1e-12 {
                    [v[0] / len, v[1] / len, v[2] / len]
                } else {
                    v
                };
                [(-v[0]) as f32, v[1] as f32, v[2] as f32]
            })
            .collect();
        let uvs: Vec<[f32; 2]> = geometry
            .uvs
            .iter()
            .map(|uv| [uv[0] as f32, (1.0 - uv[1]) as f32])
            .collect();
        let mut indices = Vec::with_capacity(geometry.indices.len());
        for tri in geometry.indices.chunks_exact(3) {
            if det >= 0.0 {
                indices.extend_from_slice(&[tri[0], tri[2], tri[1]]);
            } else {
                indices.extend_from_slice(&[tri[0], tri[1], tri[2]]);
            }
        }
        let tris = indices.len() / 3;
        model.primitives.push(LodPrimitive {
            positions,
            normals,
            uvs,
            indices,
            material,
            ..Default::default()
        });
        counters.primitives_placed += 1;
        model.log.push(format!(
            "primitive {pi} {shape}: tris={tris} material={material}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lodgen::emit::emit_glb;

    fn glb(json: &[u8], declared_json_len: u32, bin: &[u8]) -> Vec<u8> {
        let total = 12 + 8 + json.len() + 8 + bin.len();
        let short = json.len() as u32 - declared_json_len;
        let mut b = Vec::new();
        b.extend_from_slice(b"glTF");
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(&(total as u32 - short).to_le_bytes());
        b.extend_from_slice(&declared_json_len.to_le_bytes());
        b.extend_from_slice(b"JSON");
        b.extend_from_slice(json);
        b.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        b.extend_from_slice(b"BIN\0");
        b.extend_from_slice(bin);
        b
    }

    #[test]
    fn short_json_chunk_length_is_repaired_when_bin_ends_the_file() {
        let json = br#"{"asset":{"version":"2.0"},"buffers":[{"byteLength":4}]}    "#;
        assert_eq!(json.len() % 4, 0);
        let mut bytes = glb(json, json.len() as u32 - 8, &[1, 2, 3, 4]);
        sanitize_glb_json_padding(&mut bytes);
        assert_eq!(bytes, glb(json, json.len() as u32, &[1, 2, 3, 4]));
    }

    #[test]
    fn well_formed_and_unrecoverable_glbs_are_left_alone() {
        let json = br#"{"asset":{"version":"2.0"},"buffers":[{"byteLength":4}]}    "#;
        let good = glb(json, json.len() as u32, &[1, 2, 3, 4]);
        let mut bytes = good.clone();
        sanitize_glb_json_padding(&mut bytes);
        assert_eq!(bytes, good);
        let mut truncated = glb(json, json.len() as u32 - 8, &[1, 2, 3, 4]);
        truncated.pop();
        let before = truncated.clone();
        sanitize_glb_json_padding(&mut truncated);
        assert_eq!(truncated, before);

        // A wrong total length plus a small extra chunk between JSON and BIN: the
        // declared JSON parses, so the extra chunk is not folded into it.
        let mut extra = glb(json, json.len() as u32, &[1, 2, 3, 4]);
        let tail = extra.split_off(20 + json.len());
        extra.extend_from_slice(&4u32.to_le_bytes());
        extra.extend_from_slice(b"XTRA\0\0\0\0");
        extra.extend_from_slice(&tail);
        let total = (extra.len() - 8) as u32;
        extra[8..12].copy_from_slice(&total.to_le_bytes());
        let before = extra.clone();
        sanitize_glb_json_padding(&mut extra);
        assert_eq!(extra, before);
    }
    use crate::lodgen::model::LodImage;
    use serde_json::{json, Value};

    fn dummy_client() -> crate::catalyst::CatalystClient {
        crate::catalyst::CatalystClient::new("http://127.0.0.1:9")
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn texture_urls_are_fetched_over_https_only() {
        let client = dummy_client();
        for url in [
            "http://127.0.0.1:9/t.png",
            "HTTP://127.0.0.1:9/t.png",
            "ftp://x/t.png",
            "",
        ] {
            let err = fetch_cached_url(&client, None, url).unwrap_err();
            assert!(
                format!("{err:#}").contains("must use https"),
                "{url}: {err:#}"
            );
        }
        // An https URL passes the check and fails later, on the unreachable host.
        let err = fetch_cached_url(&client, None, "https://127.0.0.1:9/t.png").unwrap_err();
        assert!(!format!("{err:#}").contains("must use https"), "{err:#}");
    }

    fn entity(content: &[(&str, &str)]) -> crate::catalyst::Scene {
        crate::catalyst::Scene {
            entity_id: "BafTestEntity".to_string(),
            entity_type: "scene".to_string(),
            pointers: Vec::new(),
            content: content
                .iter()
                .map(|(f, h)| crate::catalyst::ContentEntry {
                    file: f.to_string(),
                    hash: h.to_string(),
                })
                .collect(),
            metadata: serde_json::json!({}),
        }
    }

    fn temp_cache(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "abgen-lod-assemble-test-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn chunks(glb: &[u8]) -> (Value, Vec<u8>) {
        let jlen = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json: Value = serde_json::from_slice(&glb[20..20 + jlen]).unwrap();
        let bstart = 20 + jlen;
        let blen = u32::from_le_bytes(glb[bstart..bstart + 4].try_into().unwrap()) as usize;
        (json, glb[bstart + 8..bstart + 8 + blen].to_vec())
    }

    fn rebuild(json: &Value, bin: &[u8]) -> Vec<u8> {
        rebuild_pad(json, bin, b' ', 0)
    }

    fn rebuild_pad(json: &Value, bin: &[u8], pad: u8, extra: usize) -> Vec<u8> {
        let mut jb = serde_json::to_vec(json).unwrap();
        while !jb.len().is_multiple_of(4) {
            jb.push(pad);
        }
        jb.extend(std::iter::repeat_n(pad, extra));
        let mut bb = bin.to_vec();
        while !bb.len().is_multiple_of(4) {
            bb.push(0);
        }
        let total = 12 + 8 + jb.len() + 8 + bb.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(jb.len() as u32).to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&jb);
        out.extend_from_slice(&(bb.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0x42, 0x49, 0x4E, 0x00]);
        out.extend_from_slice(&bb);
        out
    }

    fn base_material() -> LodMaterial {
        LodMaterial {
            name: "m".to_string(),
            class: AlphaClass::Opaque,
            base_color: [1.0, 1.0, 1.0, 1.0],
            cutoff: 0.5,
            image: None,
            double_sided: false,
            ..Default::default()
        }
    }

    fn tri_glb() -> Vec<u8> {
        emit_glb(&model_of(
            "tri",
            vec![tri_prim(0.0, [0.0, 0.0])],
            vec![base_material()],
            Vec::new(),
        ))
        .unwrap()
    }

    fn cube_model() -> LodModel {
        let axes: [([f32; 3], [f32; 3]); 6] = [
            ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
            ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
            ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
            ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
            ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
        ];
        let cross = |a: [f32; 3], b: [f32; 3]| {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        };
        let mut positions = Vec::new();
        let mut normals = Vec::new();
        let mut uvs = Vec::new();
        let mut indices = Vec::new();
        for (u, v) in axes {
            let n = cross(u, v);
            let base = positions.len() as u32;
            for (su, sv) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)] {
                positions.push([
                    n[0] * 0.5 + u[0] * su + v[0] * sv,
                    n[1] * 0.5 + u[1] * su + v[1] * sv,
                    n[2] * 0.5 + u[2] * su + v[2] * sv,
                ]);
                normals.push(n);
                uvs.push([su + 0.5, sv + 0.5]);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        model_of(
            "cube",
            vec![LodPrimitive {
                positions,
                normals,
                uvs,
                indices,
                material: 0,
                ..Default::default()
            }],
            vec![base_material()],
            Vec::new(),
        )
    }

    fn signed_volume(model: &LodModel) -> f64 {
        let mut v = 0.0f64;
        for prim in &model.primitives {
            for tri in prim.indices.chunks_exact(3) {
                let a = prim.positions[tri[0] as usize].map(|x| x as f64);
                let b = prim.positions[tri[1] as usize].map(|x| x as f64);
                let c = prim.positions[tri[2] as usize].map(|x| x as f64);
                v += a[0] * (b[1] * c[2] - b[2] * c[1])
                    + a[1] * (b[2] * c[0] - b[0] * c[2])
                    + a[2] * (b[0] * c[1] - b[1] * c[0]);
            }
        }
        v / 6.0
    }

    fn quat_rotate(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
        let u = [q[0], q[1], q[2]];
        let s = q[3];
        let cross = |a: [f64; 3], b: [f64; 3]| {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        };
        let uv = cross(u, v);
        let uuv = cross(u, uv);
        [
            v[0] + 2.0 * (s * uv[0] + uuv[0]),
            v[1] + 2.0 * (s * uv[1] + uuv[1]),
            v[2] + 2.0 * (s * uv[2] + uuv[2]),
        ]
    }

    /// Stores `bytes` in the content cache under their real CID, which is returned: a cached
    /// file is used only when it is the content its name says.
    fn stage(cache: &Path, bytes: &[u8]) -> String {
        let id = crate::content_hash::hash_v1(bytes);
        std::fs::write(cache.join(&id), bytes).unwrap();
        id
    }

    #[test]
    fn cached_content_is_reverified_and_a_stale_entry_is_a_miss() {
        let cache = temp_cache("reverify");
        let cid = crate::content_hash::hash_v1(b"glb bytes");

        std::fs::write(cache.join(&cid), b"glb bytes").unwrap();
        let hit = fetch_cached(&dummy_client(), Some(&cache), &cid).unwrap();
        assert_eq!(hit, b"glb bytes");

        std::fs::write(cache.join(&cid), b"written before verification").unwrap();
        assert!(fetch_cached(&dummy_client(), Some(&cache), &cid).is_err());

        let (host, _) = crate::live::stub::serve_verified(vec![(
            format!("/contents/{cid}"),
            200,
            b"glb bytes".to_vec(),
        )]);
        let client = crate::catalyst::CatalystClient::new(&format!("http://{host}"));
        assert_eq!(
            fetch_cached(&client, Some(&cache), &cid).unwrap(),
            b"glb bytes"
        );
        assert_eq!(std::fs::read(cache.join(&cid)).unwrap(), b"glb bytes");
    }

    fn summary_line(model: &LodModel) -> &str {
        model
            .log
            .iter()
            .rev()
            .find(|l| l.starts_with("summary:"))
            .unwrap()
    }

    fn place(h: &str) -> Placement {
        Placement {
            glb_hash: Some(h.to_string()),
            ..Default::default()
        }
    }

    fn asm_lane(
        ent: &crate::catalyst::Scene,
        places: &[Placement],
        cache: &Path,
        lane: model::MatLane,
    ) -> LodModel {
        assemble(&dummy_client(), ent, places, &[], 1, Some(cache), lane).unwrap()
    }

    fn asm(ent: &crate::catalyst::Scene, places: &[Placement], cache: &Path) -> LodModel {
        asm_lane(ent, places, cache, Default::default())
    }

    fn model_of(
        name: &str,
        primitives: Vec<LodPrimitive>,
        materials: Vec<LodMaterial>,
        images: Vec<LodImage>,
    ) -> LodModel {
        LodModel {
            root_name: name.to_string(),
            primitives,
            materials,
            images,
            log: Vec::new(),
        }
    }

    fn tri_prim(x0: f32, uv0: [f32; 2]) -> LodPrimitive {
        LodPrimitive {
            positions: vec![[x0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![uv0, [1.0, 0.0], [0.0, 1.0]],
            indices: vec![0, 1, 2],
            material: 0,
            ..Default::default()
        }
    }

    fn pngs(bytes: &[&[u8]]) -> Vec<LodImage> {
        bytes
            .iter()
            .map(|b| LodImage {
                bytes: b.to_vec(),
                mime: "image/png".to_string(),
            })
            .collect()
    }

    #[test]
    fn collider_strip_sibling_survives() {
        let glb = tri_glb();
        let (mut json, bin) = chunks(&glb);
        json["nodes"] = json!([
            {"children": [1, 2], "name": "root"},
            {"mesh": 0, "name": "foo_collider"},
            {"mesh": 0, "name": "keeper"}
        ]);
        json["scenes"] = json!([{"nodes": [0]}]);
        let patched = rebuild(&json, &bin);
        let cache = temp_cache("collider");
        let hcollider = stage(&cache, &patched);
        let model = asm(
            &entity(&[("m.glb", hcollider.as_str())]),
            &[place(hcollider.as_str())],
            &cache,
        );
        assert_eq!(model.total_tris(), 1);
        assert_eq!(model.primitives.len(), 1);
        let s = summary_line(&model);
        assert!(s.contains("prims_kept=1"), "{s}");
        assert!(s.contains("prims_collider_dropped=1"), "{s}");
    }

    #[test]
    fn trs_bake_lands_at_unity_coords() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("trs");
        let hcube = stage(&cache, &glb);
        let s2 = std::f64::consts::FRAC_1_SQRT_2;
        let placement = Placement {
            position: [3.0, 4.0, 5.0],
            rotation: [0.0, s2, 0.0, s2],
            scale: [1.0, 1.0, 1.0],
            ..place(hcube.as_str())
        };
        let model = asm(
            &entity(&[("cube.glb", hcube.as_str())]),
            std::slice::from_ref(&placement),
            &cache,
        );
        assert_eq!(model.primitives.len(), 1);
        let out = &model.primitives[0];
        assert_eq!(out.positions.len(), cube.primitives[0].positions.len());
        for (src, got) in cube.primitives[0].positions.iter().zip(&out.positions) {
            let lh = [-(src[0] as f64), src[1] as f64, src[2] as f64];
            let rot = quat_rotate(placement.rotation, lh);
            let unity = [
                rot[0] + placement.position[0],
                rot[1] + placement.position[1],
                rot[2] + placement.position[2],
            ];
            let builder_flipped = [-(got[0] as f64), got[1] as f64, got[2] as f64];
            for i in 0..3 {
                assert!(
                    (builder_flipped[i] - unity[i]).abs() < 1e-5,
                    "vertex {src:?}: unity expected {unity:?} got {builder_flipped:?}"
                );
            }
        }
    }

    #[test]
    fn placement_frame_is_local_no_mirror_no_offset() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("frame");
        let hcube = stage(&cache, &glb);
        let model = asm(
            &entity(&[("cube.glb", hcube.as_str())]),
            &[Placement {
                position: [88.8968276977539, 0.2825070321559906, 13.414548873901368],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        let (mn, mx) = model.bounds();
        let center = [
            (mn[0] + mx[0]) as f64 / 2.0,
            (mn[1] + mx[1]) as f64 / 2.0,
            (mn[2] + mx[2]) as f64 / 2.0,
        ];
        assert!((center[0] - -88.8968276977539).abs() < 1e-4, "{center:?}");
        assert!((center[1] - 0.2825070321559906).abs() < 1e-4, "{center:?}");
        assert!((center[2] - 13.414548873901368).abs() < 1e-4, "{center:?}");
    }

    /// Descriptor TRS (Unity, left-handed) applied to a glTF-space point:
    /// `T(-tx, ty, tz) * R(qx, -qy, -qz, qw) * S(s)`, the closed form of
    /// mirror -> Unity TRS -> mirror with `M = diag(-1, 1, 1)`.
    fn gltf_frame_apply(p: &Placement, v: [f64; 3]) -> [f64; 3] {
        let scaled = [v[0] * p.scale[0], v[1] * p.scale[1], v[2] * p.scale[2]];
        let q = [p.rotation[0], -p.rotation[1], -p.rotation[2], p.rotation[3]];
        let r = quat_rotate(q, scaled);
        [
            r[0] - p.position[0],
            r[1] + p.position[1],
            r[2] + p.position[2],
        ]
    }

    struct Roundtrip {
        positions: Vec<[f64; 3]>,
        uvs: Vec<[f32; 2]>,
        indices: Vec<u32>,
    }

    /// What glTFast import + Unity + glTFast export do to a primitive: import flips x,
    /// `v = 1 - v` and reorders each triangle `(i0, i2, i1)`; Unity applies the descriptor
    /// TRS verbatim; export applies the same three flips again.
    fn unity_roundtrip_prim(p: &Placement, src: &LodPrimitive) -> Roundtrip {
        let flip_x = |v: [f64; 3]| [-v[0], v[1], v[2]];
        let flip_v = |uvs: &[[f32; 2]]| -> Vec<[f32; 2]> {
            uvs.iter().map(|t| [t[0], 1.0 - t[1]]).collect()
        };
        let flip_winding = |idx: &[u32]| -> Vec<u32> {
            idx.chunks_exact(3)
                .flat_map(|t| [t[0], t[2], t[1]])
                .collect()
        };
        let imported: Vec<[f64; 3]> = src
            .positions
            .iter()
            .map(|v| flip_x(v.map(|x| x as f64)))
            .collect();
        let imported_uvs = flip_v(&src.uvs);
        let imported_indices = flip_winding(&src.indices);
        let unity: Vec<[f64; 3]> = imported
            .iter()
            .map(|v| {
                let scaled = [v[0] * p.scale[0], v[1] * p.scale[1], v[2] * p.scale[2]];
                let r = quat_rotate(p.rotation, scaled);
                [
                    r[0] + p.position[0],
                    r[1] + p.position[1],
                    r[2] + p.position[2],
                ]
            })
            .collect();
        Roundtrip {
            positions: unity.into_iter().map(flip_x).collect(),
            uvs: flip_v(&imported_uvs),
            indices: flip_winding(&imported_indices),
        }
    }

    fn quarter_turn_placement(h: &str) -> Placement {
        let half = std::f64::consts::FRAC_1_SQRT_2;
        Placement {
            position: [10.0, 0.0, 20.0],
            rotation: [0.0, half, 0.0, half],
            scale: [1.0, 1.0, 1.0],
            ..place(h)
        }
    }

    fn assert_close3(got: [f32; 3], want: [f64; 3], tol: f64, what: &str) {
        for i in 0..3 {
            assert!(
                (got[i] as f64 - want[i]).abs() < tol,
                "{what}: got {got:?} want {want:?}"
            );
        }
    }

    #[test]
    fn handedness_closed_form_matches_unity_roundtrip() {
        let src = tri_prim(0.0, [0.0, 0.0]);
        let glb = tri_glb();
        let cache = temp_cache("closedform");
        let htri = stage(&cache, &glb);
        let placement = quarter_turn_placement(htri.as_str());
        let model = asm(
            &entity(&[("tri.glb", htri.as_str())]),
            std::slice::from_ref(&placement),
            &cache,
        );
        assert_eq!(model.primitives.len(), 1);
        let out = &model.primitives[0];
        assert_eq!(out.positions.len(), 3);
        let sim = unity_roundtrip_prim(&placement, &src);
        for (i, p) in src.positions.iter().enumerate() {
            let v = p.map(|x| x as f64);
            let closed = gltf_frame_apply(&placement, v);
            let roundtrip = sim.positions[i];
            for k in 0..3 {
                assert!(
                    (closed[k] - roundtrip[k]).abs() < 1e-9,
                    "closed form {closed:?} vs unity roundtrip {roundtrip:?}"
                );
            }
            assert_close3(out.positions[i], closed, 1e-6, "vertex");
        }
        // Import reorders (i0, i2, i1) and export reorders it back: the simulated round trip
        // lands on the source order, and the assembly matches it.
        assert_eq!(sim.indices, src.indices);
        assert_eq!(out.indices, sim.indices);
        // v = 1 - v on import and again on export: the simulated uv is the source uv.
        assert_eq!(sim.uvs.len(), src.uvs.len());
        for ((got, want), source) in out.uvs.iter().zip(&sim.uvs).zip(&src.uvs) {
            assert!(
                (got[0] - want[0]).abs() < 1e-6 && (got[1] - want[1]).abs() < 1e-6,
                "uv {got:?} want {want:?}"
            );
            assert!(
                (want[1] - source[1]).abs() < 1e-6,
                "uv {want:?} source {source:?}"
            );
        }
        // The source normal (0,0,1) rotated a quarter turn about Y in glTF space.
        let n = gltf_frame_apply(
            &Placement {
                position: [0.0; 3],
                ..placement.clone()
            },
            [0.0, 0.0, 1.0],
        );
        assert_close3(out.normals[0], n, 1e-6, "normal");
    }

    #[test]
    fn handedness_mirror_flips_index_order_only() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("mirroridx");
        let hcube = stage(&cache, &glb);
        let ent = entity(&[("cube.glb", hcube.as_str())]);
        let plain = asm(&ent, &[place(hcube.as_str())], &cache);
        let mirrored = asm(
            &ent,
            &[Placement {
                scale: [-1.0, 1.0, 1.0],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        assert!((signed_volume(&plain) - 1.0).abs() < 1e-4);
        assert!((signed_volume(&mirrored) - 1.0).abs() < 1e-4);
        let (a, b) = (&plain.primitives[0], &mirrored.primitives[0]);
        assert_eq!(a.positions.len(), b.positions.len());
        for (p, m) in a.positions.iter().zip(&b.positions) {
            assert_close3(
                *m,
                [-(p[0] as f64), p[1] as f64, p[2] as f64],
                1e-6,
                "position",
            );
        }
        for (p, m) in a.normals.iter().zip(&b.normals) {
            assert_close3(
                *m,
                [-(p[0] as f64), p[1] as f64, p[2] as f64],
                1e-6,
                "normal",
            );
        }
        assert_eq!(a.uvs, b.uvs);
        assert_eq!(a.indices.len(), b.indices.len());
        for (ta, tb) in a.indices.chunks_exact(3).zip(b.indices.chunks_exact(3)) {
            assert_eq!(
                [tb[0], tb[1], tb[2]],
                [ta[0], ta[2], ta[1]],
                "det<0 reorders (i0, i2, i1)"
            );
        }
    }

    #[test]
    fn handedness_uv_v_unchanged() {
        let src = tri_prim(0.0, [0.25, 0.125]);
        let glb = emit_glb(&model_of(
            "tri",
            vec![src.clone()],
            vec![base_material()],
            Vec::new(),
        ))
        .unwrap();
        let cache = temp_cache("uvv");
        let htri = stage(&cache, &glb);
        let ent = entity(&[("tri.glb", htri.as_str())]);
        for placement in [
            place(htri.as_str()),
            quarter_turn_placement(htri.as_str()),
            Placement {
                scale: [-1.0, 1.0, 1.0],
                ..place(htri.as_str())
            },
        ] {
            let model = asm(&ent, std::slice::from_ref(&placement), &cache);
            let out = &model.primitives[0];
            assert_eq!(out.uvs.len(), src.uvs.len());
            for (got, want) in out.uvs.iter().zip(&src.uvs) {
                assert!(
                    (got[0] - want[0]).abs() < 1e-7 && (got[1] - want[1]).abs() < 1e-7,
                    "uv {got:?} want {want:?} under {:?}",
                    placement.scale
                );
            }
        }
    }

    #[test]
    fn winding_preserved_under_even_negative_scale() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("evenneg");
        let hcube = stage(&cache, &glb);
        let ent = entity(&[("cube.glb", hcube.as_str())]);
        let plain = asm(&ent, &[place(hcube.as_str())], &cache);
        let turned = asm(
            &ent,
            &[Placement {
                scale: [-1.0, -1.0, 1.0],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        assert!((signed_volume(&turned) - 1.0).abs() < 1e-4);
        let (a, b) = (&plain.primitives[0], &turned.primitives[0]);
        assert_eq!(a.indices, b.indices, "det>0 keeps the source index order");
        for (p, m) in a.positions.iter().zip(&b.positions) {
            assert_close3(
                *m,
                [-(p[0] as f64), -(p[1] as f64), p[2] as f64],
                1e-6,
                "position",
            );
        }
        assert_eq!(a.uvs, b.uvs);
    }

    #[test]
    fn zero_scale_placement_is_skipped() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("zeroscale");
        let hcube = stage(&cache, &glb);
        let ent = entity(&[("cube.glb", hcube.as_str())]);
        let model = asm(
            &ent,
            &[
                place(hcube.as_str()),
                Placement {
                    position: [5.0, 0.0, 0.0],
                    scale: [1.0, 0.0, 1.0],
                    ..place(hcube.as_str())
                },
            ],
            &cache,
        );
        assert_eq!(model.primitives.len(), 1);
        assert_eq!(model.total_tris(), 12);
        let (mn, mx) = model.bounds();
        assert!(
            (mn[0] + 0.5).abs() < 1e-6 && (mx[0] - 0.5).abs() < 1e-6,
            "{mn:?} {mx:?}"
        );
        let s = summary_line(&model);
        assert!(s.contains("instances=2"), "{s}");
        assert!(s.contains("prims_kept=1"), "{s}");
        assert!(s.contains("prims_zero_scale_skipped=1"), "{s}");
        assert!(
            model
                .log
                .iter()
                .any(|l| l.starts_with(&format!("placement 1 {hcube}"))
                    && l.contains("skipped zero scale")),
            "{:?}",
            model.log
        );

        let all_zero = asm(
            &ent,
            &[Placement {
                scale: [0.0, 0.0, 0.0],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        assert!(all_zero.primitives.is_empty());
        assert!(summary_line(&all_zero).contains("prims_zero_scale_skipped=1"));
    }

    #[test]
    fn mirror_scale_keeps_outward_winding() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("mirror");
        let hcube = stage(&cache, &glb);
        let ent = entity(&[("cube.glb", hcube.as_str())]);
        let plain = asm(&ent, &[place(hcube.as_str())], &cache);
        assert!((signed_volume(&plain) - 1.0).abs() < 1e-4);
        let mirrored = asm(
            &ent,
            &[Placement {
                scale: [-1.0, 1.0, 1.0],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        assert!(
            (signed_volume(&mirrored) - 1.0).abs() < 1e-4,
            "signed volume {}",
            signed_volume(&mirrored)
        );
    }

    fn tiny_png(seed: u8) -> Vec<u8> {
        let mut img = image::RgbaImage::new(2, 2);
        for (i, p) in img.pixels_mut().enumerate() {
            *p = image::Rgba([seed, i as u8 * 40, 255 - seed, 255]);
        }
        let mut cur = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
        cur.into_inner()
    }

    fn textured_tri_glb(mat_name: &str, marker: f32, png: &[u8]) -> Vec<u8> {
        emit_glb(&model_of(
            "t",
            vec![tri_prim(marker, [0.25, 0.5])],
            vec![LodMaterial {
                name: mat_name.to_string(),
                image: Some(0),
                ..base_material()
            }],
            pngs(&[png]),
        ))
        .unwrap()
    }

    #[test]
    fn uv_passthrough_and_tex_transform_bake() {
        let png = tiny_png(7);
        let glb = textured_tri_glb("m", 0.0, &png);
        let (mut json, bin) = chunks(&glb);
        json["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"]["extensions"] =
            json!({"KHR_texture_transform": {"offset": [0.1, 0.2], "scale": [2.0, 3.0]}});
        let with_xform = rebuild(&json, &bin);
        let cache = temp_cache("uv");
        let hplain = stage(&cache, &glb);
        let hxform = stage(&cache, &with_xform);
        let ent = entity(&[("a.glb", hplain.as_str()), ("b.glb", hxform.as_str())]);
        let plain = asm(&ent, &[place(hplain.as_str())], &cache);
        let uv = plain.primitives[0].uvs[0];
        assert!(
            (uv[0] - 0.25).abs() < 1e-6 && (uv[1] - 0.5).abs() < 1e-6,
            "{uv:?}"
        );
        let baked = asm(&ent, &[place(hxform.as_str())], &cache);
        let uv = baked.primitives[0].uvs[0];
        assert!(
            (uv[0] - 0.6).abs() < 1e-5 && (uv[1] - 1.7).abs() < 1e-5,
            "expected baked (0.6, 1.7) got {uv:?}"
        );
    }

    #[test]
    fn material_image_dedupe_across_glbs() {
        let png = tiny_png(9);
        let a = textured_tri_glb("matA", 0.0, &png);
        let b = textured_tri_glb("matB", 5.0, &png);
        assert_ne!(a, b);
        let cache = temp_cache("dedupe");
        let ha = stage(&cache, &a);
        let hb = stage(&cache, &b);
        let ent = entity(&[("a.glb", ha.as_str()), ("b.glb", hb.as_str())]);
        let model = asm(&ent, &[place(ha.as_str()), place(hb.as_str())], &cache);
        assert_eq!(model.images.len(), 1);
        assert_eq!(model.materials.len(), 1);
        assert_eq!(model.materials[0].name, "matA");
        assert_eq!(model.primitives.len(), 2);
        assert!(model.primitives.iter().all(|p| p.material == 0));
    }

    #[test]
    fn raw_materials_lane_keeps_source_truth_default_lane_normalizes() {
        let base_png = tiny_png(4);
        let mr_png = tiny_png(5);
        let nrm_png = tiny_png(6);
        let src = emit_glb(&model_of(
            "truth",
            vec![tri_prim(0.0, [0.25, 0.5])],
            vec![LodMaterial {
                name: "Purple".to_string(),
                base_color: [0.1854, 0.0007, 0.6921, 1.0],
                image: Some(0),
                double_sided: true,
                roughness: 0.9,
                mr_image: Some(1),
                normal_image: Some(2),
                emissive: [0.25, 0.5, 0.75],
                emissive_strength: 2.0,
                ..base_material()
            }],
            pngs(&[&base_png, &mr_png, &nrm_png]),
        ))
        .unwrap();
        let (mut json, bin) = chunks(&src);
        json["materials"][0]["pbrMetallicRoughness"]
            .as_object_mut()
            .unwrap()
            .remove("metallicFactor");
        let src = rebuild(&json, &bin);

        let cache = temp_cache("rawmat");
        let htruth = stage(&cache, &src);
        let ent = entity(&[("truth.glb", htruth.as_str())]);
        let pl = [place(htruth.as_str())];

        let raw = asm_lane(
            &ent,
            &pl,
            &cache,
            model::MatLane {
                raw_materials: true,
                ..Default::default()
            },
        );
        let m = &raw.materials[0];
        assert_eq!(m.metallic, 1.0);
        assert_eq!(m.roughness, 0.9);
        assert_eq!(m.base_color, [0.1854, 0.0007, 0.6921, 1.0]);
        assert_eq!(m.emissive, [0.25, 0.5, 0.75]);
        assert_eq!(m.emissive_strength, 2.0);
        assert!(m.double_sided);
        assert!(m.mr_image.is_some());
        assert!(m.normal_image.is_some());
        assert_eq!(raw.images.len(), 3);

        let glb = emit_glb(&raw).unwrap();
        let (json, _) = chunks(&glb);
        let mj = &json["materials"][0];
        assert_eq!(
            mj["pbrMetallicRoughness"]["metallicFactor"],
            serde_json::json!(1.0)
        );
        assert!(mj["pbrMetallicRoughness"]
            .get("metallicRoughnessTexture")
            .is_some());
        assert!(mj.get("normalTexture").is_some());
        assert_eq!(mj["doubleSided"], serde_json::json!(true));
        assert_eq!(
            mj["extensions"]["KHR_materials_emissive_strength"]["emissiveStrength"],
            serde_json::json!(2.0)
        );

        let plain = asm(&ent, &pl, &cache);
        let m = &plain.materials[0];
        assert_eq!(m.metallic, 0.0);
        assert_eq!(m.roughness, 1.0);
        assert_eq!(m.mr_image, None);
        assert_eq!(m.normal_image, None);
        assert_eq!(m.emissive_strength, 1.0);
        assert_eq!(
            m.base_color,
            model::fold_emissive([0.1854, 0.0007, 0.6921, 1.0], [0.25, 0.5, 0.75])
        );
        assert_eq!(plain.images.len(), 1);
    }

    fn mr_test_glb() -> Vec<u8> {
        let base_png = tiny_png(7);
        let mut img = image::RgbaImage::new(4, 4);
        for p in img.pixels_mut() {
            *p = image::Rgba([0, 90, 204, 255]);
        }
        let mut cur = std::io::Cursor::new(Vec::new());
        img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
        let mr_png = cur.into_inner();

        emit_glb(&model_of(
            "met",
            vec![tri_prim(0.0, [0.25, 0.5])],
            vec![LodMaterial {
                name: "Gold".to_string(),
                image: Some(0),
                metallic: 1.0,
                roughness: 0.25,
                mr_image: Some(1),
                ..base_material()
            }],
            pngs(&[&base_png, &mr_png]),
        ))
        .unwrap()
    }

    fn assemble_lane(cache: &Path, hash: &str, lane: model::MatLane) -> LodModel {
        asm_lane(&entity(&[("met.glb", hash)]), &[place(hash)], cache, lane)
    }

    #[test]
    fn fidelity_lane_carries_usable_mr_texture_per_texel() {
        let cache = temp_cache("mrcarry");
        let hmet = stage(&cache, &mr_test_glb());

        let fid = assemble_lane(
            &cache,
            hmet.as_str(),
            model::MatLane {
                fidelity: true,
                ..Default::default()
            },
        );
        let m = &fid.materials[0];
        assert_eq!(m.metallic, 1.0);
        assert_eq!(m.roughness, 0.25);
        assert!(m.mr_image.is_some());
        assert!(model::is_metal(m));
        assert_eq!(fid.images.len(), 2);

        let plain = assemble_lane(&cache, hmet.as_str(), Default::default());
        assert_eq!(plain.materials[0].metallic, 0.0);
        assert_eq!(plain.materials[0].roughness, 1.0);
        assert_eq!(plain.materials[0].mr_image, None);
        assert_eq!(plain.images.len(), 1);
    }

    #[test]
    fn fidelity_lane_folds_mismatched_mr_texture_into_effective_metallic() {
        let (mut json, bin) = chunks(&mr_test_glb());
        json["materials"][0]["pbrMetallicRoughness"]["metallicRoughnessTexture"]["texCoord"] =
            serde_json::json!(1);
        let src = rebuild(&json, &bin);
        let cache = temp_cache("mrfold");
        let hmet = stage(&cache, &src);

        let fid = assemble_lane(
            &cache,
            hmet.as_str(),
            model::MatLane {
                fidelity: true,
                ..Default::default()
            },
        );
        let m = &fid.materials[0];
        assert!((m.metallic - 0.8).abs() < 1e-3, "{}", m.metallic);
        assert_eq!(m.roughness, 0.25);
        assert_eq!(m.mr_image, None);
        assert_eq!(fid.images.len(), 1);
    }

    #[test]
    fn fidelity_lane_folds_mr_texture_with_foreign_transform() {
        let (mut json, bin) = chunks(&mr_test_glb());
        json["materials"][0]["pbrMetallicRoughness"]["metallicRoughnessTexture"]["extensions"] =
            serde_json::json!({"KHR_texture_transform": {"scale": [2.0, 2.0]}});
        let src = rebuild(&json, &bin);
        let cache = temp_cache("mrxf");
        let hmet = stage(&cache, &src);

        let fid = assemble_lane(
            &cache,
            hmet.as_str(),
            model::MatLane {
                fidelity: true,
                ..Default::default()
            },
        );
        let m = &fid.materials[0];
        assert!((m.metallic - 0.8).abs() < 1e-3, "{}", m.metallic);
        assert_eq!(m.mr_image, None);
        assert_eq!(fid.images.len(), 1);
    }

    #[test]
    fn colliding_material_names_uniquified() {
        let png_a = tiny_png(1);
        let png_b = tiny_png(2);
        assert_ne!(png_a, png_b);
        let a = textured_tri_glb("PigeonBaked", 0.0, &png_a);
        let b = textured_tri_glb("PigeonBaked", 5.0, &png_b);
        let cache = temp_cache("names");
        let ha = stage(&cache, &a);
        let hb = stage(&cache, &b);
        let ent = entity(&[("a.glb", ha.as_str()), ("b.glb", hb.as_str())]);
        let model = asm(&ent, &[place(ha.as_str()), place(hb.as_str())], &cache);
        assert_eq!(model.materials.len(), 2);
        assert_eq!(model.images.len(), 2);
        let names: HashSet<&str> = model.materials.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains("PigeonBaked"));
        assert!(names.contains("PigeonBaked_1"));
    }

    #[test]
    fn multi_placement_tri_count() {
        let glb = tri_glb();
        let cache = temp_cache("multi");
        let htri = stage(&cache, &glb);
        let ent = entity(&[("t.glb", htri.as_str())]);
        let mk = |x: f64| Placement {
            position: [x, 0.0, 0.0],
            ..place(htri.as_str())
        };
        let model = asm(&ent, &[mk(0.0), mk(10.0), mk(20.0)], &cache);
        assert_eq!(model.total_tris(), 3);
        assert_eq!(model.primitives.len(), 3);
        let s = summary_line(&model);
        assert!(s.contains("instances=3"), "{s}");
        assert!(s.contains("unique_glbs=1"), "{s}");
        assert_eq!(model.root_name, "baftestentity_1");
    }

    #[test]
    fn missing_asset_hard_fails() {
        let err = assemble(
            &dummy_client(),
            &entity(&[]),
            &[Placement {
                glb_file: Some("missing.glb".to_string()),
                ..Default::default()
            }],
            &[],
            1,
            None,
            Default::default(),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("missing.glb"), "{msg}");
        assert!(msg.contains("unresolvable"), "{msg}");
    }

    #[test]
    fn unresolvable_placement_skipped_rest_assembled() {
        let glb = tri_glb();
        let cache = temp_cache("skipunres");
        let htri = stage(&cache, &glb);
        let ent = entity(&[
            ("models/ok.glb", htri.as_str()),
            (
                "models/wearables/second_floor/A/spy_suit_lower_body.glb",
                "hspy",
            ),
        ]);
        let by_file = |f: &str| Placement {
            glb_file: Some(f.to_string()),
            ..Default::default()
        };
        let model = asm(
            &ent,
            &[
                by_file("models/wearables/second_floor/A/spy_suit_lower_body"),
                by_file("models/OK.glb"),
            ],
            &cache,
        );
        assert_eq!(model.total_tris(), 1);
        assert_eq!(model.primitives.len(), 1);
        let s = summary_line(&model);
        assert!(s.contains("instances=1"), "{s}");
        let skipped = model
            .log
            .iter()
            .any(|l| l.starts_with("skipped unresolvable") && l.contains("spy_suit_lower_body"));
        assert!(skipped, "{:?}", model.log);
    }

    #[test]
    fn assembly_records_every_deployment_file_it_read() {
        let glb = tri_glb();
        let cache = temp_cache("deps");
        let htri = stage(&cache, &glb);
        // Two deployment names share the placed hash: both are recorded, so the reuse check
        // stays conservative whichever name the scene resolved through.
        let ent = entity(&[
            ("models/Tree.glb", htri.as_str()),
            ("models/copy-of-tree.glb", htri.as_str()),
            ("models/unused.glb", "hunused"),
            ("scene-thumbnail.png", "hthumb"),
        ]);
        let (model, deps) = assemble_recording(
            &dummy_client(),
            &ent,
            &[place(htri.as_str())],
            &[],
            1,
            Some(&cache),
            Default::default(),
        )
        .unwrap();
        assert_eq!(model.total_tris(), 1);
        let want: BTreeMap<String, String> = [
            ("models/tree.glb", htri.as_str()),
            ("models/copy-of-tree.glb", htri.as_str()),
        ]
        .into_iter()
        .map(|(f, h)| (f.to_string(), h.to_string()))
        .collect();
        assert_eq!(
            deps, want,
            "lower-cased names of what was fetched, nothing else"
        );
    }

    #[test]
    fn nul_padded_json_chunk_is_tolerated() {
        let glb = tri_glb();
        let (json, bin) = chunks(&glb);
        let padded = rebuild_pad(&json, &bin, 0, 4);
        assert!(crate::gltf::parse(&padded, ".glb", None, false, true).is_err());
        let cache = temp_cache("nulpad");
        let hnul = stage(&cache, &padded);
        let model = asm(
            &entity(&[("t.glb", hnul.as_str())]),
            &[place(hnul.as_str())],
            &cache,
        );
        assert_eq!(model.total_tris(), 1);
    }

    #[test]
    fn emitted_glb_reparses() {
        let cube = cube_model();
        let glb = emit_glb(&cube).unwrap();
        let cache = temp_cache("reparse");
        let hcube = stage(&cache, &glb);
        let model = asm(
            &entity(&[("cube.glb", hcube.as_str())]),
            &[Placement {
                position: [1.0, 2.0, 3.0],
                ..place(hcube.as_str())
            }],
            &cache,
        );
        let out = emit_glb(&model).unwrap();
        let back = model::from_glb_bytes(&out, &model.root_name).unwrap();
        assert_eq!(back.total_tris(), model.total_tris());
        let (a_min, a_max) = model.bounds();
        let (b_min, b_max) = back.bounds();
        for i in 0..3 {
            assert!((a_min[i] - b_min[i]).abs() < 1e-5);
            assert!((a_max[i] - b_max[i]).abs() < 1e-5);
        }
    }

    #[test]
    fn only_404s_and_absent_cids_count_as_missing_content() {
        let not_found = anyhow::anyhow!("404 https://peer.test/content/contents/bafy")
            .context("fetch content bafy");
        assert!(is_missing_content(&not_found));
        let local = anyhow::anyhow!("local content store has no CID bafy: not found");
        assert!(is_missing_content(&local));
        let transient =
            anyhow::anyhow!("GET /contents/bafy: HTTP 503").context("fetch content bafy");
        assert!(!is_missing_content(&transient));
    }

    #[test]
    fn plane_with_zero_z_scale_is_kept_and_rotated() {
        use super::super::primitives::{PrimitiveMaterial, PrimitiveShape, PrimitiveSpec};
        let by_file: HashMap<String, String> = HashMap::new();
        let file_by_hash: HashMap<&str, &str> = HashMap::new();
        let fetch = |hash: &str| -> Result<Vec<u8>> { bail!("no glb {hash}") };
        let fetch_texture = |src: &TextureSource| -> Result<Vec<u8>> { bail!("no {src:?}") };
        let half = std::f64::consts::FRAC_1_SQRT_2;
        let plane = |scale: [f64; 3]| PrimitivePlacement {
            spec: PrimitiveSpec::simple(PrimitiveShape::Plane),
            material: PrimitiveMaterial::default(),
            position: [8.0, 1.0, 8.0],
            // 90 degrees about Y: the plane's +-Z normal turns into +-X
            rotation: [0.0, half, 0.0, half],
            scale,
        };
        let (model, _) = assemble_from_recording(
            "plane_1",
            &by_file,
            &file_by_hash,
            &[],
            &[plane([4.0, 2.5, 0.0]), plane([0.0, 2.5, 1.0])],
            &fetch,
            &fetch_texture,
            Default::default(),
        )
        .unwrap();
        // flat along its own Z: drawn; collapsed along X: skipped
        assert_eq!(model.primitives.len(), 1);
        assert!(summary_line(&model).contains("primitives_zero_scale_skipped=1"));
        for n in &model.primitives[0].normals {
            let turned = (n[0].abs() - 1.0).abs() < 1e-6;
            assert!(turned && n[1].abs() < 1e-6 && n[2].abs() < 1e-6, "{n:?}");
        }
    }

    #[test]
    fn primitives_assemble_like_glb_instances() {
        use super::super::primitives::{
            PrimitiveMaterial, PrimitiveShape, PrimitiveSpec, PrimitiveTexture, WrapMode,
        };
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let by_file: HashMap<String, String> = HashMap::new();
        let file_by_hash: HashMap<&str, &str> = HashMap::new();
        let fetch = |hash: &str| -> Result<Vec<u8>> { bail!("no glb {hash}") };
        let fetch_texture = |src: &TextureSource| -> Result<Vec<u8>> {
            match src {
                TextureSource::Hash(h) if h == "hpng" => Ok(png.clone()),
                other => bail!("unavailable {other:?}"),
            }
        };
        let textured = PrimitiveMaterial {
            texture: Some(PrimitiveTexture {
                source: TextureSource::Hash("hpng".to_string()),
                wrap: WrapMode::Repeat,
            }),
            ..Default::default()
        };
        let at = |spec: PrimitiveSpec,
                  material: PrimitiveMaterial,
                  position: [f64; 3],
                  scale: [f64; 3]| {
            PrimitivePlacement {
                spec,
                material,
                position,
                rotation: [0.0, 0.0, 0.0, 1.0],
                scale,
            }
        };
        let prims = vec![
            at(
                PrimitiveSpec::simple(PrimitiveShape::Box),
                textured.clone(),
                [8.0, 0.5, 8.0],
                [2.0, 1.0, 2.0],
            ),
            at(
                PrimitiveSpec::simple(PrimitiveShape::Plane),
                PrimitiveMaterial {
                    color: [0.0, 0.0, 1.0, 0.5],
                    class: AlphaClass::Blend,
                    texture: Some(PrimitiveTexture {
                        source: TextureSource::Url("https://x.test/t.png".to_string()),
                        wrap: WrapMode::Clamp,
                    }),
                    ..Default::default()
                },
                [0.0; 3],
                [1.0; 3],
            ),
            at(
                PrimitiveSpec::simple(PrimitiveShape::Sphere),
                PrimitiveMaterial::default(),
                [1.0; 3],
                [0.0; 3],
            ),
            at(
                PrimitiveSpec::simple(PrimitiveShape::Box),
                textured,
                [-3.0, 0.0, 0.0],
                [1.0; 3],
            ),
        ];
        let (model, fetched) = assemble_from_recording(
            "prims_1",
            &by_file,
            &file_by_hash,
            &[],
            &prims,
            &fetch,
            &fetch_texture,
            Default::default(),
        )
        .unwrap();
        // The content texture is a dependency of the build; the URL one is not content.
        assert_eq!(fetched, BTreeSet::from(["hpng".to_string()]));

        // zero-scale sphere skipped; the two textured boxes share one material + image
        assert_eq!(model.primitives.len(), 3);
        assert_eq!(model.images.len(), 1);
        assert_eq!(model.images[0].mime, "image/png");
        assert_eq!(model.materials.len(), 2);
        let s = summary_line(&model);
        assert!(s.contains("primitives=3"), "{s}");
        assert!(s.contains("primitives_zero_scale_skipped=1"), "{s}");
        assert!(s.contains("primitive_textures_failed=1"), "{s}");

        let cube = &model.primitives[0];
        let cube_mat = &model.materials[cube.material];
        assert_eq!(cube_mat.class, AlphaClass::Opaque);
        assert_eq!(cube_mat.image, Some(0));
        assert_eq!(cube_mat.base_color, [1.0; 4]);
        assert_eq!(model.primitives[2].material, cube.material);
        assert_eq!(cube.positions.len(), 24);
        assert_eq!(cube.indices.len(), 36);
        // descriptor (8, 0.5, 8) scaled (2, 1, 2): x lands mirrored like a GLB instance
        let mut mn = [f32::INFINITY; 3];
        let mut mx = [f32::NEG_INFINITY; 3];
        for p in &cube.positions {
            for i in 0..3 {
                mn[i] = mn[i].min(p[i]);
                mx[i] = mx[i].max(p[i]);
            }
        }
        for (got, want) in mn.iter().zip([-9.0f32, 0.0, 7.0]) {
            assert!((got - want).abs() < 1e-6, "min {mn:?}");
        }
        for (got, want) in mx.iter().zip([-7.0f32, 1.0, 9.0]) {
            assert!((got - want).abs() < 1e-6, "max {mx:?}");
        }
        // Unity's bottom-left V became glTF's top-left
        assert_eq!(cube.uvs[0], [1.0, 0.0]);
        assert_eq!(cube.uvs[16], [0.0, 1.0]);
        // the export conversion (mirror + reversed winding) keeps faces front-facing
        for t in cube.indices.chunks_exact(3) {
            let (a, b, c) = (
                cube.positions[t[0] as usize],
                cube.positions[t[1] as usize],
                cube.positions[t[2] as usize],
            );
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let face = [
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ];
            let n = cube.normals[t[0] as usize];
            assert!(face[0] * n[0] + face[1] * n[1] + face[2] * n[2] > 0.0);
        }

        // URL texture failed → colour-only blend material
        let plane = &model.primitives[1];
        let plane_mat = &model.materials[plane.material];
        assert_eq!(plane_mat.class, AlphaClass::Blend);
        assert_eq!(plane_mat.image, None);
        assert_eq!(plane_mat.base_color, [0.0, 0.0, 1.0, 0.5]);
        assert_eq!(plane.positions.len(), 8);

        emit_glb(&model).unwrap();
    }

    #[test]
    fn nothing_to_assemble_fails() {
        let by_file: HashMap<String, String> = HashMap::new();
        let file_by_hash: HashMap<&str, &str> = HashMap::new();
        let fetch = |hash: &str| -> Result<Vec<u8>> { bail!("no glb {hash}") };
        let fetch_texture = |_: &TextureSource| -> Result<Vec<u8>> { bail!("no texture") };
        let err = assemble_from(
            "empty_1",
            &by_file,
            &file_by_hash,
            &[],
            &[],
            &fetch,
            &fetch_texture,
            Default::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no placements"));
    }
}
