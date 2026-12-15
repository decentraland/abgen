# Parity posture

Where `abgen`'s reproduction of the legacy converter's output is byte-exact, where it is
deterministic-but-configurable, and where it drops to render/visual equivalence.

## Byte parity: the deterministic profile

The deterministic profile's output is bit-identical across rebuilds and compile targets, held by two
gates:

- **Native reproducibility.** With the deterministic profile selected, 32 representative bundles
  reproduce bit-for-bit against a frozen baseline.
- **Cross-target parity.** The native converter (with `ABGEN_JPEG_GLB_9C=1`) and the WebAssembly build
  agree on 56/56 measured bundle hashes. The wasm self-gate independently compares 26 windows/mac/webgl
  bundle hashes across 8 format fixtures (JPEG, crunched DXT5 normals, Draco, gamma,
  KHR_texture_transform, generated tangents, multi-material, a two-parcel scene with a baked LOD) — all
  bit-identical, wasm vs native.

Every byte-path transcendental is routed through a single pure-Rust math implementation on both
targets, so the two cannot drift.

The SIMD lanes are part of the same contract. On aarch64, NEON implementations (DXT1, BC5, the BC7
estimator/evaluator/color/alpha/mip paths, resize, the LZ4 hash batch) are bit-identical to the
scalar/x86 lanes, enforced by in-module NEON-vs-scalar parity tests plus pinned corpus hashes
(`crate/tests/bc7_parity.rs`, `o15_parity.rs`, `dxt1_corpus_hash.rs`), which run on the arm64 CI
lane.

## The native default trades bytes for fidelity on GLB-embedded JPEG

Native default JPEG decode uses turbojpeg: measurably closer to the upstream oracle but not
bit-reproducible across platforms (SIMD IDCT isn't portable). `ABGEN_JPEG_GLB_9C=1` switches to a
vendored libjpeg9c integer-ISLOW path that *is* bit-reproducible — the deterministic profile the byte
gates above are defined on.

Scoped to a small, bounded slice of output:

- It affects **only GLB-embedded JPEGs** — about **10 of 205** measured bundles. Standalone `.jpg`
  texture bundles are byte-identical under either decoder.
- On those ~10 bundles the deterministic path differs from upstream by a **worst-case mean channel
  delta of ~3/255** (turbojpeg: ~0.03/255); roughly half are ~equal either way.

The gap is sub-perceptual: deterministic is the right default for reproducibility, turbojpeg for
closest-to-upstream fidelity — hence the env switch, not a hard-coded choice.

## Remaining texture delta vs upstream is encoder block choice

Aside from JPEG decode, the largest residual per-texel differences are all **BC7-vs-BC7 at identical
dimensions and mip counts**: our encoder and upstream's pick different blocks/partitions for the same
input. Not closable byte-wise — two compliant BC7 encoders may disagree — and it lands in the
render-noise class, not a change in what a texture depicts.

## Normal maps bound from scene code are linear, unlike upstream

The legacy converter classifies a standalone image only by how the entity's glTFs use it, so an
image the scene binds solely through an SDK `Material` (`bumpTexture`) ships as an sRGB colour
texture. The explorer loads that same file as a linear normal map when it fetches it raw (local
preview, or with bundles off), so the bundled copy renders differently from what the creator saw.
`abgen` also reads the scene's scripts for `bumpTexture` bindings (`crate/src/scriptrefs.rs`) and
builds those images as linear, packed normal maps, the same output a glTF-referenced normal map
gets. The classification is part of the image bundle's digest, so affected bundles are renamed and
rebuilt rather than reused. The scan is lexical: a path held in a constant declared elsewhere, or a
file name assembled from fragments, is not resolved. As a fallback for those, an image no glTF
references whose name ends in `_normalMap` (case-insensitive) *and* whose
pixels decode as a normal map is classified the same way. Upstream reads neither file names nor
scene code.

## Skybox textures in worlds keep 4096x2048

The legacy converter caps every standalone image at the platform size (1024 on desktop), which
blurs a texture that fills the whole view. In a world entity (`metadata.worldConfiguration.name`),
`abgen` caps an image named `*_skybox` (case-insensitive) to fit 4096x2048 instead, keeping its aspect
ratio. The cap is part of the image bundle's name (`naming::SKYBOX_CAP_POLICY`), so a world's copy
never collides with a city scene's capped copy of the same file in the shared corpus. Only the
standalone lane applies it: an image a GLB embeds or resolves keeps the platform cap inside that
GLB's bundle, and the offline corpus tools do not apply it.

The Bevy variants lane follows both rules: a code-bound or `_normalMap` image takes the `normal` slot
(BC5), and a world `*_skybox` image is encoded under the same 4096x2048 box as a variant of its own
(`{cid}_{slot}_skybox`) instead of `BEVY_TEXTURE_MAX`.

The Unity explorer does not load the scene sky from these bundles. It fetches the image set on the
scene's `Skybox` component through the media converter and, in a world, asks for the same 4096x2048
box whatever the file is called; an image that is only named `*_skybox` gets the standard size there.
So the two sides agree only when a world's sky image is both named `*_skybox` and set on the `Skybox`
component, which is the convention to give creators:

| Sky image in a world | `abgen` outputs | Unity explorer |
|---|---|---|
| Named `*_skybox` and set on `Skybox` | 4096x2048 | 4096x2048 |
| Set on `Skybox`, any other name | platform cap | 4096x2048 |
| Named `*_skybox`, used as a regular texture | 4096x2048 | standard size |

## KTX2 ingest: no upstream to match, and no change for PNG/JPEG

The legacy converter never decoded KTX2 (`KHR_texture_basisu`), so a UASTC KTX2 texture has no
reference bundle to be byte-gated against. Its decoded RGBA8 is the full-resolution picture, top row
first (KTX2's default `"rd"` orientation, which the extension requires), and goes through the same
encoders as a PNG: the gate for it is the visual one below, against the same picture shipped as PNG.

The regression contract is the other direction: **every PNG/JPEG-only scene must stay
byte-identical.** KTX2 handling only engages on KTX2 bytes (magic sniffed before any other decoder),
on a texture with no core `source`, or on a `.ktx2` file name, so the byte gates above are unchanged.
Bundle *names* move only for glTFs that declare `KHR_texture_basisu` or carry a KTX2 image (the
`ktx2` recipe) and GLBs that reference an external `.ktx2` (a new dependency extension).

## Wearables: render parity, not byte parity

Wearable bundles **cannot be byte-gated against upstream by anyone**: upstream does not serve the
wearable asset-bundle payloads, and the remaining manifests have no payloads behind them.
Validated by **render/visual comparison** instead.

## The visual gate

The byte gates can't speak to encoder-block noise or wearables. The check for both is a **Unity render
gate**: convert with `abgen`, render the result and the upstream bundle in a Unity host, compare images
(screenshots + diff heatmaps) into pass/fail verdicts.
