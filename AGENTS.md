# Agent instructions

## Official identity

- Keep committed Cargo workspace and local lockfile package versions at `0.0.0`. Use `deploy/cpa-runtime/prepare-release.py` to stamp the official release into a build copy; do not commit transient build-version changes.
- For the same official release, entry point and target platform, preserve upstream names and version information byte-for-byte: Cargo packages/binaries, version output, initialize metadata, User-Agent, originator and telemetry identity.
- Never invent product/client names, version numbers or suffixes. Compare with the matching official source and release artifact before changing identity-related code.
- Preserve official target distinctions: `codex-cli` builds `codex`; `codex-app-server` builds `codex-app-server`. Do not rename a target or fake another entry point's version output.
- CPA methods are model-only app-server extensions. Describe actual behavior with capabilities; do not add private protocol numbers or use product/source metadata as a gate. Keep isolated experimental image package names separate from official runtime identity.

## Working conventions

- Keep repository documentation in its existing language (English).
- Inspect branch/worktree state before editing; preserve unrelated changes and other worktrees.
- Follow `docs/install.md` for service builds and checks; use the pinned Rust toolchain and the root `justfile`.
- Regenerate protocol artifacts through `codex-rs/app-server-protocol/scripts/write_schema_fixtures.py`; do not hand-edit generated schemas or SDK types.

## Focused checks

| Change                  | Command                                                                                           |
| ----------------------- | ------------------------------------------------------------------------------------------------- |
| Service/worker behavior | From `codex-rs`: `cargo test -p codex-app-server --lib --test all cpa_`                           |
| Prepared byte streams   | From `codex-rs`: `cargo test --locked -p codex-api --test prepared_bytes`                         |
| Runtime identity        | `CODEX_TEST_BINARY=/absolute/path/to/codex-app-server node deploy/cpa-runtime/check-identity.mjs` |
| Release stamping        | `python3 deploy/cpa-runtime/test_prepare_release.py` (Python 3.11+)                               |
| Rust formatting         | From `codex-rs`: `cargo fmt --all --check`                                                        |

## References

- Service API: `docs/codex-server-api.md`
- Deployment and image layout: `deploy/cpa-runtime/README.md`
- Official identity comparison: `codex-rs/app-server/docs/cpa-official-identity.md`
- Release source selection: `deploy/cpa-runtime/release-version`, `deploy/cpa-runtime/prepare-release.py`
- Contribution policy: `docs/contributing.md`; security policy: `SECURITY.md`

## Commit attribution

- Include `Co-Authored-By: Codex <noreply@openai.com>` in commits authored by this agent.

## Local build and test cleanup

- Before compiling, check free space, active jobs and ownership of old outputs. Remove confirmed, inactive test binaries, intermediate files and job-specific caches from earlier runs. Preserve source, tracked fixtures, user edits, live services and unrelated or unverified data.
- Use a unique temporary directory for each verification run. Redirect build caches, test binaries, temporary files and generated test assets there. Keep only source and required version-controlled outputs in the checkout. Do not retain test executables or intermediate build products.
- Budget for peak disk use plus OS headroom. When capacity is tight, serialize projects, branches, architectures and test suites. Build and test one stage, remove its outputs, then check available space before proceeding. Reduce concurrency and disable unnecessary debug or incremental output. Keep all required checks.
- Prefer the smallest compatible database and image for each check. Reuse compatible local images. Use SQLite in memory when sufficient, and run required real database versions one at a time with minimal fixtures, bounded temporary storage and task-specific resources. Use multi-stage builds and avoid loading test images unless execution requires them.
- On success, failure or cancellation, stop job-owned processes and remove temporary binaries, caches, generated assets, test databases, containers, volumes, image tags and build layers created for verification. Use exit cleanup and check for leftovers after interruptions. Never prune shared caches, volumes or images indiscriminately.
- Verify the Git state, disk space and absence of test artifacts before handoff. Keep only concise redacted verification evidence outside the checkout. Report any resource that could not be safely removed.
