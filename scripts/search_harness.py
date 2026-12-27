"""Build the standalone search probes using the cached Ember test dependencies."""
import json
import os
import subprocess
from pathlib import Path


CRATES = (
    "unicode_normalization", "unicode_segmentation", "sha2", "uuid", "parking_lot",
    "jterm_core", "jterm_engine", "dirs", "base64", "smallvec", "unicode_width",
    "regex", "log", "image", "flate2", "serde", "serde_json", "libc",
)


def dependency_args(deps):
    """Accept a flat deps directory or a Cargo profile with per-unit outputs."""
    build = deps / "build" if (deps / "build").is_dir() else deps
    units = list(build.glob("ember/*/fingerprint/test-lib-ember.json"))
    if units:
        # Cargo's per-unit layout can contain incompatible host/target variants
        # of the same crate. Match the direct dependencies of the latest actual
        # test executable, excluding check/clippy units that only have metadata.
        def executable(unit):
            root = unit.parent.parent
            return root / "out" / f"ember-{root.name}"

        unit = max(
            (u for u in units if executable(u).is_file()),
            key=lambda u: executable(u).stat().st_mtime_ns,
            default=None,
        )
        if unit is None:
            raise SystemExit("Build the Ember library tests with cargo test --lib --no-run first")
        required = {
            name: value.to_bytes(8, "little").hex()
            for _, name, _, value in json.loads(unit.read_text())["deps"]
        }
        paths = sorted(build.glob("*/*/out"))
    else:
        required = {}
        paths = [deps / "deps" if (deps / "deps").is_dir() else deps]

    args = []
    for path in paths:
        args.extend(["-L", f"dependency={path}"])
    libraries = {}
    for path in paths:
        for lib in path.glob("lib*-*.rlib"):
            name = lib.name[3:].rsplit("-", 1)[0]
            if name not in CRATES:
                continue
            if units:
                stamp = path.parent / "fingerprint" / f"lib-{name}"
                if not stamp.is_file() or stamp.read_text().strip() != required.get(name):
                    continue
            if name not in libraries or lib.stat().st_mtime_ns > libraries[name].stat().st_mtime_ns:
                libraries[name] = lib
    for name in CRATES:
        if name not in libraries:
            raise SystemExit(
                f"Missing {name} under {deps}. Run cargo test --lib --no-run "
                "and pass the profile directory (such as --deps target/debug)."
            )
        args.extend(["--extern", f"{name}={libraries[name]}"])
    return args


def compile_probe(source, temp, deps, *, timed=False):
    crate = temp / "test.rs"
    crate.write_text(source)
    cmd = [os.environ.get("RUSTC", "rustc"), "--edition=2021", "--test", "-C", "debuginfo=0"]
    # The controller probe enforces the production wall-clock deadline. Keep
    # assertions and overflow checks enabled while exercising optimized code.
    if timed:
        cmd += ["-C", "opt-level=1", "-C", "debug-assertions=yes", "-C", "overflow-checks=yes"]
    cmd += [str(crate), *dependency_args(deps), "-o", str(temp / "tests")]
    root = Path(__file__).resolve().parents[1]
    subprocess.run(cmd, check=True, env={**os.environ, "CARGO_MANIFEST_DIR": str(root)})
