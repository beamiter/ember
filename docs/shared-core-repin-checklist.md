# Shared core release repin checklist

Treat a core revision change as a release-wide update, not only a root Cargo
edit. Use the same exact published 40-character revision for every live edge.
Do not replace revision strings in historical fixture provenance or captured
oracle source locks: those identify the original production implementation.

## Update live dependencies and metadata

1. Update the production and development `jterm_core` pins and the
   `jterm_engine` and `jterm_protocol` pins in root `Cargo.toml`. Let Cargo
   update `Cargo.lock` from the published Git source.
2. Update both `font-group-harness/Cargo.toml` core/engine pins and regenerate its
   separate `Cargo.lock` with Cargo. Do not merely edit the lockfile source string.
3. Update the exact core URL in `deny.toml` `sources.allow-git`. Keep unknown Git
   sources denied; do not widen the allowlist to accommodate a forgotten pin.
4. Update `frontend_core_revision` in `vendor/host-adapter-bundle.json`.
   Preserve `public_core_base`, `adapter_source_core_base`, the companion
   revision, source hashes and bundled bytes as historical export records.
5. Update `packaging/jterm-core-production.json` with the published revision,
   Git tree, recursive NAR hash of the complete Git export and dates of the
   local and remote checks. Preserve the historical subset archive and its
   provenance during a production repin. See [the packaging guide](../packaging/README.md)
   for the separate archive refresh procedure.

## Required verification before publication

```sh
python3 scripts/check-shared-core-pin.py --self-test
python3 scripts/check-shared-core-pin.py
python3 tools/check-host-bundle.py
cargo fmt --manifest-path tools/native-feedback-harness/Cargo.toml -- --check
cargo test --locked --manifest-path tools/native-feedback-harness/Cargo.toml
cargo clippy --locked --manifest-path tools/native-feedback-harness/Cargo.toml --all-targets -- -D warnings
python3 font-group-harness/run.py
(cd packaging && sha256sum -c jterm-core-src.tar.gz.sha256)
git diff --check
```

If refreshing the historical archive, run the exporter twice and compare output
hashes for reproducibility. Review root and harness Cargo lock sources, host
`frontend_core_revision`, exact deny allowlist URL and production receipt together.
Search the previous revision across
the repository; classify every remaining hit as historical evidence or a live
dependency before committing. Do not rewrite frozen test baselines to pass a
repin. Keep all build output and generated scratch files out of the commit.

Run the affected engine/consumer tests and security source check as well. After
publication, inspect CI for the exact new commit, including Native frame receipt
state, font harness and security jobs; a successful push is not CI acceptance.
