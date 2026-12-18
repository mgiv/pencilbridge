# Security Policy

## About PencilBridge's security model

PencilBridge is designed for a **trusted local network (LAN) only**:

- The embedded HTTP server serves static PWA assets and `/health` without authentication.
- The WebSocket stream (screen frames) and input injection require the six-character pairing code shown in the desktop app, passed as `/ws?k=<code>`.
- There is **no TLS, no rate limiting, no encryption at rest and no internet-facing hardening**. Do not expose port 8770 to the public internet or untrusted networks.
- Screen capture runs with the privileges of the desktop user, and connected clients with the pairing code can control the mouse.

## Reporting a vulnerability

Please **do not** open a public issue for security problems. Report them privately
through the repository's GitHub Security Advisories ("Report a vulnerability") or
by contacting the maintainers directly. Include steps to reproduce, affected
platform/commit, and impact. We aim to acknowledge reports promptly and will
credit reporters unless you prefer otherwise.

## Supported versions

Security fixes target the latest release and the repository's default branch.
