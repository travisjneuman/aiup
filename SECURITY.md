# Security policy

## Supported version

Security fixes ship in the latest signed GitHub Release (`vYYYY.MM.DD-NN`). Older releases and locally modified copies are not maintained as separate supported versions.

## Report a vulnerability privately

Do not open a public issue for a vulnerability or include exploit details, credentials, tokens, private inventory, or machine-specific logs in public content.

Use GitHub's **Security -> Report a vulnerability** flow for this repository. Include the affected command or file, impact, reproduction conditions, and a minimal redacted proof. No response-time or disclosure-date promise is made.

Non-sensitive hardening suggestions and ordinary bugs can use the [public bug form](https://github.com/travisjneuman/aiup/issues/new?template=bug.yml).

## Security boundaries

aiup is a local-first native binary that scans inventory locally and never uploads it. Normal runs do not fetch self-updates automatically. When you run `aiup self-update`, it fetches `release-v2.json`, `SHA256SUMS`, and `SHA256SUMS.sig` from GitHub Releases, verifies the Ed25519 signature and SHA-256 checksums, and atomically replaces the installed binary.

Selected checks, installs, and updates contact Homebrew, system package managers, npm, PyPI, GitHub Releases, or documented vendor endpoints. Review [`docs/privacy.md`](docs/privacy.md) and [`docs/install.md`](docs/install.md) before reporting behavior that crosses one of those boundaries.
