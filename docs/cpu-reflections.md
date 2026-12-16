# Reflection profiles on software adapters

Use the global `--cpu-profile` option or set `SR_CPU_PROFILE` before creating a renderer. The CLI argument takes precedence. Hardware adapters always use the reference policy. No project changes are required.

| Profile | Raster behaviour on software adapters |
| --- | --- |
| `reference` (default) | Use the project's original raster samples and full-resolution screen-space reflections (SSR). |
| `adaptive` | Preserve raster samples. Trace reflection corrections at half width and height with 48 steps and five refinements on smooth surfaces, 24 steps and three refinements on rougher surfaces. |
| `planar` | Use adaptive SSR and replace ray marching on one eligible horizontal floor with a mirrored geometry pass. |
| `fast` | Use the planar policy and one raster sample for 3D. This also reduces antialiasing in projects without SSR. Thin lines and small type may alias. |

For example, with an output named `master`:

```sh
scene-render encode scene.xml --output master --cpu-profile adaptive -o adaptive.mp4
scene-render render scene.xml --frames 24..72 --bench --stats --json --cpu-profile planar
```

The second command reports the effective profile in the result. On adapters with timestamp queries, the frame log shows `three-cpu-trace`, `three-cpu-resolve` and, when a receiver is found, `three-planar`. Use a fixed profile across all workers for a delivery. Switching the effective profile invalidates incremental frame fingerprints.

## How the paths differ

Both optimizations require a perspective raster camera with `screenSpaceReflections="true"`. Orthographic cameras, nonidentity clip transforms, planet shells and targets smaller than 64 pixels on either axis keep the original reflection pass. The colour and coverage of the base image stay at full resolution. The smaller texture stores signed changes in linear radiance. The resolve checks nearby depth and normals before applying the filtered correction. Odd extents round up.

Planar mode estimates one floor from the largest visible, axis-aligned, opaque slab or quad below the eye. It checks the four top corners, thickness, material roughness and mesh complexity. It excludes displaced or normal-mapped receivers, deformed meshes and shadow catchers. Selection is per frame, so a camera switching between floors may change the selected receiver. If no slab is eligible the adaptive path remains active. Only near-horizontal pixels on the selected plane use the reflected image.

The reflected view mirrors geometry around the selected plane, reverses winding, clips below the plane and uses its own depth target. It includes opaque and masked meshes outside the primary frustum when visible to the reflected view. Its lighting approximates diffuse environment, ambient, directional, unlit and emissive contributions. It does not recursively render reflections, shadows, local lights, transparency or transmission. The result can differ from reference SSR, especially where the reflected object is outside the main camera. The extra pass may cost more than adaptive SSR on geometry-heavy scenes.

## Reproduce a comparison

On Linux, build both revisions using the same toolchain and profile, for example `cargo build -p scene-render --profile ci --locked`. Keep separate copies of the executables. Provide a single project with a video output called `master` and at least 72 frames at 24 fps. Set the first frame, frame count and integer frame rate explicitly for other material. The destination must be new.

```sh
LP_NUM_THREADS=5 SR_THREADS=3 taskset -c 0-5 python3 tools/bench_cpu_reflections.py \
    ./before ./after scene.xml results
```

The script requires Python 3, FFmpeg and ffprobe. It warms each mode, runs fresh encode processes in forward and reverse order with one time segment, checks stream settings, saves raw logs, and computes full-frame SSIM against the original encode. The new default also gets a control encode. Compare SHA-256 values for deterministic outputs. The separate rendering benchmark warms two frames internally and excludes video encoding. Instrumentation can affect its timing. The script expects a software adapter. It never modifies the project.
