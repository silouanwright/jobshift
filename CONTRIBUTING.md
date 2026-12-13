# Contributing to JobShift

Issues, bug reports, hardware compatibility fixes, and pull requests are welcome.

JobShift is actively used on AMD ROCm + Hyprland + Arch Linux, so contributions and testing on **NVIDIA GPUs**, **GNOME / KDE / Sway / X11**, **laptops (thermal & battery)**, **multi-GPU setups**, and other Linux distributions are especially valuable.

## Reporting Issues

Before opening a bug report, run:

```bash
jobshift doctor --json
jobshift status --json
```

Include that output (removing any private job labels if needed), your Linux distro, desktop/compositor, GPU vendor, and `pueue --version`.

## Submitting Pull Requests

1. Fork the repository and create a branch from `main`.
2. Keep hardware- or compositor-specific logic behind the existing traits in `src/` (`QueueBackend`, `IdleProvider`, `GpuProvider`, `GameDetector`, `SystemInterface`) so the governor state machine stays deterministic and unit-testable.
3. Add unit or CLI integration tests (`tests/cli.rs`) for new behavior or bug fixes.
4. Run the full local check suite before opening a PR:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

If you change CLI flags or subcommands, verify `jobshift spec` and `jobshift submit --help` remain clean and accurate.

## AI-Assisted Contributions

AI-assisted pull requests and issue reports are welcome. The same standard applies to every PR regardless of how it was written:

- **Own the change:** Read and understand the diff before opening a PR.
- **Verify locally:** Pass `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`, and state clearly what you tested on live hardware versus unit tests.
- **Stay focused:** Keep PRs scoped to a real bug or concrete improvement rather than broad speculative rewrites.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in JobShift shall be dual-licensed under `MIT OR Apache-2.0` (matching [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)), without any additional terms or conditions.
