# Proving the dedicated Registry and CDN path through Catalyst

This replay uses two real deployed scenes and the Windows and Mac files published
under [the dedicated manifest path](https://abgen-cdn.decentraland.org/dcl-dev/manifest/QmPLuDaGMm3YkBA46PeKQhfRhN1nc7aookKWka7mRFndaH_mac.json).
The two scenes deliberately have different published versions. One version
configured in abgen cannot resolve both.

## Run the replay

Use an isolated Catalyst checkout at `a36c12673279a43cb5130cff635fcdd3df659b4d`.
Build this PR’s abgen binary (`cargo build --locked -p abgen --bin abgen`).
Copy `catalyst-route-test.rs` beside
`services/catalyst/explore/src/api/tests.rs` as
`published_registry_cutover_proof.rs`. Append the following to `tests.rs`.

```rust
#[path = "published_registry_cutover_proof.rs"]
mod published_registry_cutover_proof;
```

In the Catalyst checkout, build the test with
`cargo test --locked --manifest-path services/catalyst/Cargo.toml -p catalyst-explore --lib --no-run`.
Use the path to the `catalyst_explore-<hash>` test executable that Cargo prints.
The Cargo builds use the normal project toolchains and abgen requires CMake
for its Draco dependency.

Fetch the public fixtures with curl before isolating the network.

```sh
python3 replay.py capture /path/to/fixture
```

Mount the fixture, this proof directory and both Linux binaries read-only in a
Linux container with `--network none`. Use an image with Python 3 and the same C
runtime as the builds. Mount a writable task-specific temporary directory. Inside
the container, run the following with the paths of the mounted binaries.

```sh
python3 -B /proof/replay.py run /bin-mount/abgen /bin-mount/catalyst_explore /fixture
```

The replay checks the network boundary, HTTP status codes, Registry versions and
build dates, full bytes for one asset per manifest, the warm Catalyst cache, and
the number of origin requests. It also exercises a missing manifest, a failed
conversion, a temporarily unavailable manifest and Catalyst’s active-entity
denylist. The unreachable-legacy control demonstrates why leaving a failing
primary source configured can block a working result origin.

## Local cutover settings

For the abgen process, point at the local Catalyst content URL and the published
bundle prefix. Supply the node’s local worlds content URL if Registry world lookups
are in scope.

```dotenv
ABGEN_CATALYST_URL=http://127.0.0.1:5141/content
ABGEN_UPSTREAM_AB_REGISTRY=manifests
ABGEN_UPSTREAM_AB_CDN=https://abgen-cdn.decentraland.org/dcl-dev
```

For the local Catalyst process, route the Registry to the local abgen instance.
Set the empty CDN variable explicitly so the mirror posture does not supply its
default. The result CDN is also used by Catalyst’s conversion publication path,
so it must correspond to the converter this installation uses.

```dotenv
EXPLORER_REGISTRY_SOURCE_URL=http://127.0.0.1:5147
ABGEN_RESULT_CDN=https://abgen-cdn.decentraland.org/dcl-dev
ABGEN_UPSTREAM_AB_CDN=
```

The evidence covers the two POST lookup routes and Catalyst’s read-through
file route. A broader rollout needs a catalogue and world bootstrap check,
the signed status paths, and a fresh converter publication observed through
the node. The native 200-pointer request limit remains in effect.
