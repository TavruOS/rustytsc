# Desktop authentication and integration

Early slice of upstream M5/M6 ([PLAN.md](PLAN.md)). Preserve the planned GTK4 launcher and per-session process model; no KDE-only dependency. Implement in order, with separate reviewable changes.

## 1. Graphical authentication
- [ ] Private launcher/session IPC for credentials, certificates and untrusted-file consent. Preserve explicit CLI/headless mode and existing test FD path. Fail closed on cancellation, timeout or UI failure. Sanitize server/file text; preserve certificate mismatch and redirection protections. No secrets in argv, environment, logs or files.

## 2. Secure credential storage
- [ ] Desktop-neutral Secret Service provider compatible with KDE Wallet where its service is available and GNOME Keyring. Explicit opt-in; scope by canonical host/port, account/domain and gateway versus target; save only after successful authentication. Respect /public and /prompt, support deletion and locked/unavailable wallet without plaintext fallback. Zeroize secret buffers where possible.

## 3. Desktop integration
- [ ] Install desktop entry and application/x-rdp MIME association with safe single-file argument handling, no shell interpolation and no forced default association. Graphical review of destination, publisher/certificate and requested redirections; never implicitly trust downloaded files. Preserve signed-file validation and parser hardening.

## Acceptance gates
- [ ] Unit and IPC tests for cancellation, malformed input, credential isolation, failed auth, wallet unavailable, public mode, certificate changes and untrusted files; regression tests for existing CLI and live suite.
- [ ] Build/test on KDE Wayland and GNOME Wayland; verify file-manager launch, successful and failed logins, wallet opt-in/delete, and no terminal for normal GUI flow. Record results and security review before marking complete.

Keep rendering and RemoteApp out of scope. Coordinate with upstream before submission. Status: planned, not implemented or qualified.
