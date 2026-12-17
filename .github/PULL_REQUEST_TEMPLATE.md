## Summary

Describe the focused change and the user-visible behavior it affects.

## Review notes

List what you reviewed and any relevant limitations. Keep source review separate from runtime evidence, and do not claim checks that were not run.

## Checklist

- [ ] The diff is scoped to this change and contains no credentials, private inventory, personal-machine paths, or unrelated formatting.
- [ ] Public claims match the current native Rust binary behavior on macOS, Linux, and Windows (`docs/install.md`, `docs/status.md`).
- [ ] When catalog sources changed, `aiup catalog --sync-docs` ran once and updated `docs/catalog.md`, `site/catalog.json`, and `showcase.json` in the same commit.
- [ ] Accepted media and brand assets were not regenerated unless this pull request explicitly reviews those bytes.
- [ ] Install, update, remove, cleanup (bulk preview only, single `bc:` `--apply` only, no `--zap`, no `~/Library` deletion), telemetry, and privilege boundaries remain accurate.
