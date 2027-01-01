# Contributing to RustyRAR

Thank you for your interest in contributing to **RustyRAR**! RustyRAR is a multi-platform archive manager with a shared Rust engine, a Tauri v2 desktop application, a command-line interface, and a native Linux desktop application.

The upstream project is maintained by [Sujalx77](https://github.com/Sujalx77). This guide describes the current repository layout and the verification commands used by the project.

---

## 1. Project overview

- **Upstream repository:** [Sujalx77/Rustyrar](https://github.com/Sujalx77/Rustyrar)
- **Default branch:** `main`
- **Maintainer:** [Sujalx77](https://github.com/Sujalx77) (Sujalx7)
- **License:** [MIT](LICENSE)
- **Website:** https://sujalx77.github.io/Rustyrar/
- **Primary language:** Rust

### Main components

| Path | Purpose |
| --- | --- |
| `crates/rustyrar-core` | Shared archive engine, format handlers, extraction, and security checks |
| `crates/rustyrar-cli` | Command-line interface |
| `crates/rustyrar-shell` | Windows shell integration library |
| `desktop/` | Tauri v2, React, TypeScript, and Vite application |
| `crates/rustyrar-native/` | Native eframe desktop application, used for Linux |
| `macos/` | macOS app and Finder Sync integration |
| `packaging/linux/` | Linux RPM and AppImage packaging |
| `scripts/` | Windows installer and shell integration scripts |

The root Cargo workspace and `crates/rustyrar-native` are separate Cargo workspaces. When changing native Linux code, run formatting and checks for that manifest separately.

## 2. Prerequisites

Install the tools needed for the component you are changing:

| Tool | Purpose |
| --- | --- |
| [Rust stable](https://rustup.rs/) | Rust engine, CLI, and desktop backends |
| [Node.js 22](https://nodejs.org/) and npm | Tauri frontend |
| A C/C++ toolchain | Native dependencies and build scripts |
| [7-Zip](https://www.7-zip.org/) | Required by archive-engine tests that use external archive fixtures |

Platform-specific development dependencies:

- **Windows:** Use the MSVC Rust toolchain and Visual Studio C++ Build Tools. The desktop app uses Tauri v2.
- **Linux:** The native app uses eframe on Wayland or X11. Building it requires a C/C++ toolchain, `pkg-config`, and the development files for bzip2 and xkbcommon. At runtime, an OpenGL driver and `xdg-desktop-portal` with a file chooser backend are required.
- **macOS:** The Tauri application and Finder Sync integration have platform-specific files under `macos/`.

No `.env.example` setup is required by the current repository.

## 3. Clone and build

Clone the upstream repository:

```bash
git clone https://github.com/Sujalx77/Rustyrar.git
cd Rustyrar
```

### Rust workspace

The root workspace contains the core engine, CLI, Windows shell library, and Tauri backend. The Tauri build expects the frontend output directory to exist:

```bash
mkdir -p desktop/dist
cargo check --locked --workspace
cargo test --locked --workspace
```

For the core engine and CLI test suite, use the same focused command as CI:

```bash
cargo test --locked --no-fail-fast -p rustyrar-core -p rustyrar-cli
```

### Native Linux application

The native Linux application has its own manifest and target directory:

```bash
cargo build --release --locked --manifest-path crates/rustyrar-native/Cargo.toml
cargo build --release --locked -p rustyrar-cli
```

The Linux RPM and AppImage packaging script is `packaging/linux/build-packages.sh`. It expects the built desktop and CLI executables, RPM build tools, desktop-file validation tools, and AppImage tooling. See [the Linux packaging script](packaging/linux/build-packages.sh) and [the Linux workflow](.github/workflows/linux.yml) for the exact packaging environment.

### Tauri frontend

```bash
cd desktop
npm ci
npm run dev
```

Create a production frontend build with:

```bash
npm run build
```

The build script runs TypeScript compilation before Vite, so it also performs the frontend type check.

## 4. Verification before submitting a PR

Run checks for the parts you changed. The commands below reflect the current workspace layout and CI checks.

### Formatting

From the repository root:

```bash
cargo fmt --all -- --check
cargo fmt --manifest-path crates/rustyrar-native/Cargo.toml -- --check
```

### Root Rust workspace

```bash
mkdir -p desktop/dist
cargo check --locked --workspace
cargo test --locked --no-fail-fast -p rustyrar-core -p rustyrar-cli
```

The core tests use 7-Zip for some external fixture and disk-image checks. Install it before running the full suite.

### Native Linux smoke test

This integration test is ignored by default because it opens GUI windows. Run it only from a graphical Wayland or X11 session:

```bash
cargo test --release --locked \
  --manifest-path crates/rustyrar-native/Cargo.toml \
  --test linux -- --ignored
```

### Frontend

```bash
cd desktop
npm ci
npm run build
```

The build includes TypeScript checking; there is currently no separate `lint` script in `desktop/package.json`.

## 5. Branches, commits, and pull requests

Create a focused branch from the latest upstream `main`. Suggested branch prefixes:

```text
feature/short-description
fix/short-description
docs/short-description
chore/short-description
```

Use clear conventional commit messages:

```text
type(scope): short description
```

Common types include `feat`, `fix`, `docs`, `chore`, `refactor`, `test`, `build`, and `ci`.

To contribute from a fork:

1. Push your branch to your fork of `Sujalx77/Rustyrar`.
2. Open a pull request from that branch into the upstream `main` branch.
3. Describe the problem, the change, and the verification commands you ran.
4. Keep each pull request focused on one concern. Split large changes into smaller reviewable contributions.
5. Address maintainer feedback and rerun the relevant checks when requested.

## 6. Security and conduct

Do not report security vulnerabilities in public issues. Use the repository's private vulnerability reporting process or contact the maintainer through GitHub.

Be respectful and constructive when communicating with the maintainer and other contributors. Keep discussions focused on improving RustyRAR.

## Additional resources

- [README.md](README.md) — features, supported formats, and user/build instructions
- [LICENSE](LICENSE) — MIT license
- [Brand guidelines](docs/brand-guidelines.md)
- [Linux context menu documentation](docs/linux-context-menu.md)
- [Tauri v2 documentation](https://tauri.app/v2/)
- [Rust documentation](https://doc.rust-lang.org/)

Thank you for helping make RustyRAR better!
