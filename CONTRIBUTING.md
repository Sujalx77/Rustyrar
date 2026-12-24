# Contributing to RustyRAR

Thank you for your interest in contributing to **RustyRAR**! RustyRAR is a fast, memory-safe, multi-threaded desktop archive manager built in Rust and Tauri v2, maintained by [Sujalx77](https://github.com/Sujalx77).

This guide explains how to set up your development environment, verify your changes, and submit pull requests.

---

## 1. Maintainer & Repository Overview

- **Repository:** [Sujalx77/Rustyrar](https://github.com/Sujalx77/Rustyrar)
- **Default branch:** `main`
- **Maintainer:** [Sujalx77](https://github.com/Sujalx77) (Sujalx7)
- **License:** [MIT](LICENSE) (Copyright 2026 Sujalx7)
- **Homepage:** https://sujalx77.github.io/Rustyrar/
- **Primary language:** Rust
- **Tech stack:** Rust, Tauri v2, Node.js / npm, TypeScript, Vite, GitHub Actions

All contributions should target the `main` branch unless otherwise discussed with the maintainer.

---

## 2. Prerequisites & Local Development Setup

RustyRAR is a multi-language project. You will need the Rust toolchain, Node.js/npm, and a C compiler for native bindings.

### Required tools

| Tool | Purpose |
|------|---------|
| [Rust](https://rustup.rs/) | Core library, CLI, and Tauri backend |
| [Node.js](https://nodejs.org/) + npm | Desktop frontend (Vite + TypeScript) |
| C compiler (e.g. `gcc`, `clang`, or MSVC) | Native Rust bindings / build scripts |

### Environment variables

Copy `.env.example` to `.env` in the relevant package directories and fill in the values. Refer to `.env.example` for the exact variable names expected by the project. Do not commit your `.env` file.

### Clone the repository

```bash
git clone https://github.com/Sujalx77/Rustyrar.git
cd Rustyrar
```

### Rust workspace setup

The Rust code lives in a Cargo workspace:

- `crates/rustyrar-core` — archive format detection and operations library
- `crates/rustyrar-cli` — command-line interface
- `crates/rustyrar-native` — native desktop integration
- `desktop/src-tauri` — Tauri v2 backend for the desktop app

From the repository root, you can build and test the Rust workspace:

```bash
cargo build
cargo test
```

### Desktop frontend setup

The Tauri frontend lives in `desktop/`:

```bash
cd desktop
npm install
npm run dev        # Start the Vite dev server
npm run build      # Production build
```

### Platform-specific notes

- **Windows:** Ensure you have the Rust MSVC toolchain and Visual Studio Build Tools installed.
- **Linux:** See `crates/rustyrar-native/tests/linux.rs` and `scripts/build-app.sh` for Linux packaging details.
- **macOS:** See `macos/` for app bundle and Finder Sync extension configuration.

---

## 3. Exact Verification Commands Before Submitting a PR

Before opening a pull request, run the following checks from the repository root (or the appropriate subdirectory) to ensure your changes pass the project's build, test, and lint gates.

### Rust workspace

```bash
# Format all Rust code
cargo fmt --all

# Check for compiler warnings
cargo check --all-targets

# Run the full test suite
cargo test --all-targets

# Run clippy lints
cargo clippy --all-targets -- -D warnings
```

### Existing test files

The repository contains automated tests that must pass:

- `crates/rustyrar-core/tests/archive_roundtrip.rs` — archive round-trip tests
- `crates/rustyrar-native/tests/linux.rs` — Linux native integration tests

Run them explicitly:

```bash
cargo test --test archive_roundtrip
cargo test --test linux --manifest-path crates/rustyrar-native/Cargo.toml
```

### Desktop frontend (Tauri + Vite)

```bash
cd desktop

# Install dependencies
npm install

# Type-check
npx tsc --noEmit

# Lint (if configured in package.json)
npm run lint

# Build for production
npm run build
```

### CI workflows

The project uses GitHub Actions for deployment and releases:

- `.github/workflows/pages.yml` — deploys the website to GitHub Pages
- `.github/workflows/release.yml` — builds and publishes releases

Your PR should not break these workflows. If you modify build scripts, Tauri config, or frontend assets, verify that the corresponding workflow still applies.

---

## 4. Branch Naming, Commit & Pull Request Process

### Branch naming

Create a feature branch from `main` using one of the following patterns:

```
feature/short-description
fix/short-description
docs/short-description
chore/short-description
```

Example:

```bash
git checkout -b feature/add-zstd-support
git checkout -b fix/linux-context-menu
```

### Commit guidelines

Write clear, conventional commit messages:

```
type(scope): short description

Optional body explaining the "why" and any breaking changes.
```

Common types: `feat`, `fix`, `docs`, `chore`, `refactor`, `test`, `build`, `ci`.

Example:

```
feat(core): add Zstandard archive detection

Detect .zst files via magic bytes and expose through the Format enum.
```

### Pull request workflow

1. Push your branch to your fork of `Sujalx77/Rustyrar`.
2. Open a pull request against `main`.
3. Fill out the PR template (if present) with a clear description of changes, linked issues, and verification steps you performed.
4. The maintainer ([Sujalx77](https://github.com/Sujalx77)) will review your PR. Be prepared to address review comments and re-run verification commands if requested.
5. Once approved, the maintainer will merge your branch into `main`.

Please keep PRs focused on a single concern. Large refactors should be split into smaller, reviewable changes.

---

## 5. Security Vulnerability Reporting & Code of Conduct

### Security vulnerabilities

If you discover a security vulnerability in RustyRAR, **do not open a public issue**. Instead, contact the maintainer directly through GitHub or the repository's security advisory process so the issue can be addressed before public disclosure.

### Code of conduct

By participating in this project, you agree to interact respectfully with other contributors and the maintainer. Harassment, hate speech, and disruptive behavior will not be tolerated. Maintainers have the right to remove comments, issues, or PRs that violate these expectations.

---

## Additional resources

- [README.md](README.md) — project overview and usage
- [LICENSE](LICENSE) — MIT license text
- [docs/brand-guidelines.md](docs/brand-guidelines.md) — branding and design guidelines
- [Tauri v2 documentation](https://tauri.app/v2/) — desktop framework reference
- [Rust documentation](https://doc.rust-lang.org/) — language reference

Thank you for helping make RustyRAR better!
