# Security Policy

## Supported Versions

The following versions of RustyRAR are currently supported with security updates:

| Version | Supported | Notes |
|---------|-----------|-------|
| `main` (default branch) | ✅ Yes | Active development branch; security patches are applied here first. |
| Latest stable release | ✅ Yes | Published via GitHub Releases at https://github.com/Sujalx77/Rustyrar/releases |
| Older releases | ❌ No | Please upgrade to the latest release or build from `main`. |

**Default branch:** `main`

---

## Reporting a Vulnerability

We appreciate your efforts to responsibly disclose security issues. Please **do not** open public GitHub issues or discussions for security vulnerabilities.

### Private reporting channels

Report security vulnerabilities privately using one of the following methods:

1. **GitHub Private Vulnerability Reporting (preferred)**
   Submit a draft security advisory directly through GitHub:
   https://github.com/Sujalx77/Rustyrar/security/advisories/new

2. **Email the maintainer**
   Contact the repository owner directly at the public email listed on their GitHub profile:
   https://github.com/Sujalx77

3. **Mention the maintainer**
   You may reference `@Sujalx77` in your report so the maintainer is notified.

### What to include

To help us triage quickly, please include as much of the following as possible:

- A clear description of the vulnerability and its impact
- Steps to reproduce (including affected archive formats: 7z, RAR, ZIP, TAR, Zstd)
- The affected component (e.g., `crates/rustyrar-core`, `desktop/src-tauri`, `crates/rustyrar-cli`)
- Affected versions or commits
- Proof-of-concept code or screenshots, if applicable
- Suggested remediation (optional)

---

## Triage, Acknowledgement & Patch Timeline (SLA)

| Stage | Target Timeframe | Details |
|-------|------------------|---------|
| **Initial acknowledgement** | Within 3 business days | You will receive confirmation that your report was received and is being reviewed. |
| **Triage & severity assessment** | Within 7 business days | We will classify the issue, assign a severity, and confirm whether it affects supported versions. |
| **Status updates** | Every 7 days | Until the issue is resolved or publicly disclosed, you will receive periodic status updates. |
| **Patch development** | Depends on severity | Critical issues are prioritized; patches are developed against `main` and backported to the latest stable release when feasible. |
| **Public disclosure / CVE** | After patch is released | We coordinate disclosure with you and may request a CVE through GitHub Security Advisories. |

If you do not hear from us within the initial acknowledgement window, please re-submit via the GitHub advisory form or email.

---

## Repository-Specific Security Model & Secret Handling

### Authentication & authorization model

RustyRAR is a **local-first desktop archive manager** built with Rust and Tauri v2. It does not implement user accounts, OAuth, or server-side authentication. All archive operations (create, extract, list, preview, test) run locally on the user's machine.

### API routes & Tauri commands

The desktop frontend (`desktop/src/`) communicates with the Rust backend (`desktop/src-tauri/`) via Tauri IPC commands exposed in `desktop/src-tauri/src/lib.rs` and related command modules. These commands handle:

- Archive listing and extraction (`listArchive`, `startExtract`)
- Archive creation and testing (`startCreate`, `startTest`)
- Entry preview (`previewArchiveEntry`)
- Context menu integration and desktop shortcuts

Because these commands execute with the privileges of the local user, any vulnerability in command argument handling, path validation, or archive parsing could lead to local code execution, path traversal, or arbitrary file access.

### Environment variables that must remain secret

The following environment variables and secrets must **never** be committed to the repository or exposed in public issues, pull requests, or logs:

- GitHub personal access tokens used in CI/CD (`.github/workflows/release.yml`, `.github/workflows/pages.yml`)
- Code-signing certificates and keys for Windows/macOS releases
- Any API keys for third-party services integrated into the updater (`crates/rustyrar-native/src/updater.rs`, `desktop/src-tauri/src/updater.rs`)

If you accidentally discover a secret in the repository, report it immediately through the private channels above and do not share it publicly.

### Security-relevant code areas

Security researchers should pay particular attention to:

- `crates/rustyrar-core/src/security.rs` — core security validation logic
- `crates/rustyrar-core/src/ops.rs` — archive read/write operations
- `crates/rustyrar-core/src/formats/` — format-specific parsers (7z, RAR, ZIP, TAR, Zstd)
- `desktop/src-tauri/src/` — Tauri command handlers and native bindings
- `crates/rustyrar-native/src/updater.rs` and `desktop/src-tauri/src/updater.rs` — auto-update logic

---

## Policy scope

This policy covers the RustyRAR repository at https://github.com/Sujalx77/Rustyrar and all crates under the `crates/` directory, the Tauri desktop application under `desktop/`, the CLI under `crates/rustyrar-cli/`, and native bindings under `crates/rustyrar-native/`.

It does **not** cover third-party websites, the GitHub Pages site at https://sujalx77.github.io/Rustyrar/, or third-party dependencies (e.g., Tauri, Vite, 7-Zip bindings). Vulnerabilities in dependencies should be reported to their respective maintainers.

---

## Acknowledgments

We credit security researchers who responsibly disclose vulnerabilities. If you wish, your name or handle will be acknowledged in the release notes or security advisory for the patch.

---

## License

RustyRAR is licensed under the MIT License (Copyright 2026 Sujalx7). See `LICENSE` for details.

---

*Maintained by Sujalx7 (@Sujalx77)*
