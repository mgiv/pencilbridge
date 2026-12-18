## Summary

<!-- What changed and why? -->

## Platform tested

- [ ] Windows
- [ ] Linux (X11 / XWayland) — session/compositor:
- [ ] WSL2
- [ ] Not platform-specific (docs/tooling only)

## Checklist

- [ ] `cargo test --locked` passes (and `node --check web/app.js` if web assets changed)
- [ ] Wire protocol changes are backward compatible or capability-negotiated and documented in `docs/PROTOCOL.md`
- [ ] 1080p ceiling, preset keys and complete-frame pacing are preserved (or the change is explained and benchmarked)
- [ ] OS-specific code lives in the platform backend files; other targets still compile
- [ ] Docs/CHANGELOG updated for user-visible, protocol or platform changes
- [ ] No tests move a real desktop pointer or capture private screens
