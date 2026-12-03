# ADR-0003: Unprivileged Per-User IPC, Zero Admin Daemon, and RAII Handle Safety

- **Status:** Proposed (Phase 1 Architect)
- **Date:** 2026-12-03

## Context

Diagnostic analysis of the user's existing `GooglePinyinDaemon.exe` (v2.7.25.128) revealed two critical failure modes that this replacement must structurally eliminate:
1. It launches via a Scheduled Task running with **`Highest` (Administrator) privileges**, creating an unnecessary privilege-escalation attack surface for a legacy input tool.
2. It leaks Windows kernel handles continuously (~480–495 handles/hour, reaching `22,600+` handles within 2 days).

Additionally, because a Windows IME processes every keystroke (including passwords in non-password fields, private chats, and sensitive documents), security boundaries and privacy guarantees are critical.

## Decision

1. **Zero Elevated Background Processes:** `pinyin_server.exe` runs strictly as the logged-in standard user (**Medium Integrity**). It is launched via an unprivileged `HKCU\...\Run` entry (with a quoted executable path) or on-demand from `pinyin_tsf`. No Windows Service and no Elevated Scheduled Task are ever created.
2. **Per-User SID-Scoped, ACL-Restricted Named Pipe:**
   - Pipe path: `\\.\pipe\PinyinIme.<USER_SID>.v1`.
   - Security descriptor DACL grants read/write ONLY to the current user SID (`OWNER_USER`) and `ALL APPLICATION PACKAGES` (`S-1-15-2-1`, required for UWP/Edge/WinUI AppContainer apps). Other local users, remote SMB clients (`PIPE_REJECT_REMOTE_CLIENTS`), and `Everyone` are explicitly denied.
3. **RAII-Enforced Resource & Handle Safety:**
   - Every Win32 `HANDLE`, GDI/Direct2D resource, and COM interface pointer MUST be wrapped in an owning RAII type (`windows::Win32::Foundation::Owned<HANDLE>`, `ComPtr`/smart wrapper, or custom `Drop` struct); raw `HANDLE` fields without deterministic `Drop` are forbidden in Phase 4 audit.
   - `pinyin_ctl status` exposes live process `open_handles` and `private_memory_bytes`, and CI/Phase 5 enforces `INV-10` (10,000-cycle handle-stability soak test, `delta <= 16` handles).
4. **Zero Network & Keystroke Privacy Invariant:**
   - Zero network crates (`reqwest`, `hyper`, `std::net`, WinHTTP/WinInet) are permitted in the workspace (`cargo-deny` bans them in CI).
   - Release logs never record raw keystrokes, pre-edit strings, or committed text.

## Consequences

- **Positive:**
  - Eliminates the elevated-daemon attack surface and cross-user pipe hijacking risks.
  - Structurally prevents handle leaks through Rust ownership + RAII + automated soak verification.
  - Guarantees 100% offline privacy for user typing.
- **Negative / Trade-offs:**
  - Elevated applications (High Integrity, e.g., an Admin terminal or Admin Notepad) cannot connect to a Medium-Integrity pipe if UIPI/Mandatory Label blocks them unless the pipe's SACL explicitly sets a Medium-or-Low mandatory integrity label (`S:(ML;;NW;;;LW)`). Phase 2 Threat Modeling (`threat_model.md`) must verify the exact DACL + SACL combination so UWP AppContainers (Low/AppContainer) and elevated host apps can connect safely without exposing the pipe to other users.
