# Provenance

## Clean-room reimplementation

`abgen` is a clean-room reimplementation of the legacy Decentraland
[asset-bundle-converter](https://github.com/decentraland/asset-bundle-converter), derived from
**observed output bundles** and **public format documentation** — UnityFS container layout, GLTF/GLB,
texture codecs — never from reading the converter's source. The LOD and converter lanes in particular:
where the format is ambiguous, the answer comes from bytes produced by the reference pipeline, never
from its code.

## Reproducible releases

Each release is **versioned and tagged**; the release pipeline
([`.github/workflows/release.yml`](.github/workflows/release.yml)) builds every target **once**.
The Linux binaries are built by **Nix from the committed `flake.lock`** — a hermetic, pinned
derivation anyone can reproduce locally with `nix build`, which is a stronger guarantee than
re-running the same build in CI; the archives bundle the loader and libraries behind the `abgen`
entry script, so they run on any Linux with no host requirements. The Windows and macOS binaries
are built with a pinned Rust toolchain, `--locked` against the committed `Cargo.lock`, and a fixed
`SOURCE_DATE_EPOCH` — a constant, not the commit date, so the same source yields the same bytes at
any tag.

## Vendored shader bundles

The two platform-global `DCL/Scene` shader bundles under `crate/shader/` are generated Decentraland
content artifacts harvested from the production CDN and sha256-pinned (verified by
`scripts/bootstrap-runtime.sh`, hard-verified by the converter at load):

- `scene_ignore_windows` — sha256 `5a5ce6694c85b77be165e367fc510f2c8f06a05fa1422330fcff4c3793d6c4b5`, harvested from the production `ab-cdn.decentraland.org` (v41 build); the canonical URL 404s, so the vendored copy is the source of truth.
- `scene_ignore_mac` — sha256 `4c8519343778b9806d985129dc0c2c7b7ae97c17d0cfb17a30e66189ad591ce9`, harvested from <https://ab-cdn.decentraland.org/v38/bafkreieitxq5m5n64cj2gtxx3xyvfmb67qtmh5qdqgh6oqml7mxpkmexce/dcl/scene_ignore_mac> (the per-entity form is the only one the production CDN serves).

The remaining shader-allowlist names (`scene_ignore_linux`, `lit_ignore_*`, `scene_texarray_ignore_*`)
aren't vendored because they don't exist upstream: both URL forms 404 on the production CDN, so serving
404 for them is production parity, not a gap.

## Third-party components

The canonical license summary for abgen's vendored code. Three decoders are vendored as reduced source
subsets with local build shims, each under its upstream license: **crunch** (CRN/DXT transcoder,
Zlib), **draco** (mesh decoder, MIT / Apache-2.0), **libjpeg9c** (baseline JPEG, IJG license). Only the
decode paths `abgen` needs are included, plus thin C/C++ glue to build them in this tree; full
unmodified license texts live under [`crate/third_party/`](crate/third_party/).

**basisu** (Basis Universal KTX2 transcoder, Apache-2.0) is vendored differently: it is pure Rust and
pinned to an exact crates.io release rather than reduced by hand. `crate/third_party/basisu/` holds
`basisu` 0.1.0 byte-for-byte as published (crate sha256 and upstream revision in its
`upstream.lock.json`, every imported file's digest in `upstream-files.sha256`), with four reviewed
patches applied: bounded sizes and offsets for untrusted headers, bounded Zstandard decoding on
`ruzstd` 0.9.1 from crates.io, the ETC1S transcoders removed (abgen takes UASTC only), and the
crate's dev-dependencies dropped so their exact `wasm-bindgen-test` pin cannot reach abgen's
lockfiles. The first three, and the import itself, are the copy `decentraland/dcl-one` ships for the
explorer's KTX2 path; the fourth is abgen's. `checksums.sha256` pins every shipped file and patch,
and `python3 crate/third_party/basisu/verify.py` checks them and replays the patches offline
against the published digests. The test fixtures `crate/testdata/uastc_8.ktx2` and
`uastc_6.ktx2` (8x8 and 6x6 UASTC gradients, `basisu -uastc -ktx2`) come from the same dcl-one
change.

The Bevy lane's audio variants (`crate/src/bevyvariants/audio.rs`, feature `bevy-variants`) use two
crates.io dependencies, pinned to exact versions and not vendored in-tree (variant bytes are CIDs, so
a version change is an `AUDIO_GEN` bump): **symphonia** 0.5.5 and its codec crates (pure-Rust
MP3/Ogg Vorbis/WAV/PCM decoder, MPL-2.0) and **vorbis_rs** 0.5.6 (Ogg Vorbis encoder, BSD-3-Clause)
with its `aotuv_lancer_vorbis_sys` 0.1.6 and `ogg_next_sys` 0.1.5 crates, which build the libvorbis
(aoTuV and Lancer patchsets) and libogg C sources they carry (BSD-3-Clause, Xiph.Org and aoTuV
copyright notices). Licences are as declared in each published crate's `Cargo.toml` and `COPYING`.

One of symphonia's codec crates is vendored the way basisu is: `crate/third_party/symphonia-codec-vorbis/`
holds **symphonia-codec-vorbis** 0.5.5 (MPL-2.0) byte-for-byte as published (crate sha256 and
upstream revision in its `upstream.lock.json`, every imported file's digest in
`upstream-files.sha256`), with two patches applied. The first bounds the codebooks of a Vorbis setup
header in total entries (2^17), total lookup values (2^20) and total decode table blocks (2^14, about
32 MiB of tables) before anything is allocated for them, since those counts follow from header fields
of a few bytes, and it refuses a codebook of no dimensions. The limits are several times what
libvorbis writes at any quality, channel count and rate. The second allows two lints that
abgen's clippy run, which covers this copy and its tests and is newer than upstream's, reports on the
published code (`clippy::explicit_counter_loop` crate-wide, `clippy::never_loop` on one test); it
changes no code. The changed files carry a notice of modification below
their licence header; the published crate has no licence file of its own. symphonia's `vorbis`
feature is off, so this copy is the only Vorbis decoder in the build, and
`bevyvariants::audio::codecs` registers it. `checksums.sha256` pins every shipped file, and
`python3 crate/third_party/symphonia-codec-vorbis/verify.py` checks them and replays the patches
offline against the published digests. A `rustfmt.toml` in the directory keeps `cargo fmt` from
rewriting the pinned bytes.

## Content hashing

`crate/src/content_hash.rs` recomputes the CID of fetched content (UnixFS CIDv0, raw-leaf and
DAG-PB CIDv1) so that content addressed by a CID is verified before use. It is written from the
public IPFS CID, multihash and UnixFS specifications and the Decentraland content-server
convention (256 KiB chunks, balanced trees of at most 174 links), with no new dependency. Its test
vectors are `ipfs add` output, the digests of the empty and `hello world` inputs, and trees of
one, three and 175 chunks that match the `decentraland/dcl-one` hashing tests and an independent
encoder.
