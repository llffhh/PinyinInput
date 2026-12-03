# ADR-0001: Native Windows 11 TSF Split-Process Architecture in Rust (`windows-rs`)

- **Status:** Proposed (Phase 1 Architect)
- **Date:** 2026-12-03

## Context

The user wants a modern Windows 11 replacement for **Google Pinyin IME 2.7** (`GOOGLEPINYIN2.IME`), built in **Rust (`windows-rs`)**, that works seamlessly across all Windows 11 applications (64-bit desktop apps, 32-bit desktop apps, UWP/WinUI/AppContainer apps, and elevated apps) without repeating Google Pinyin 2.7's legacy IMM32 limitations or handle-leaking Admin daemon.

Two core architectural axes require an explicit decision:
1. **TSF vs. Legacy IMM32 vs. Keyboard Hook:** IMM32 (`.ime`) is deprecated on Windows 11 and fails in modern UWP/Store/WinUI apps. A global keyboard hook (`WH_KEYBOARD_LL`) cannot integrate into the Windows language bar, cannot track TSF inline compositions cleanly, and is blocked from elevated windows by UIPI. Windows **Text Services Framework (TSF)** is the only first-class system IME architecture on Windows 11.
2. **Monolithic In-Proc DLL vs. Split-Process (Thin TSF DLL + Per-User Engine/UI Host):** Windows loads a TSF COM DLL directly into *every* GUI application process (both 64-bit and 32-bit). Loading a 20–50 MB Pinyin dictionary, SQLite WAL engine, and Direct2D candidate bar inside every host process would multiply RAM/commit usage across dozens of Chrome/Edge/Electron processes and break inside sandboxed UWP AppContainers that cannot write to `%LOCALAPPDATA%`.

## Decision

Adopt a **Split-Process TSF Architecture** implemented in **Rust (`1.85.0`)** with Microsoft's official **`windows` (`0.58.0`)** crate:
1. **`pinyin_tsf` (Thin In-Proc COM DLL, compiled for both `x86_64-pc-windows-msvc` and `i686-pc-windows-msvc`):** Implements only the minimal TSF COM interfaces (`ITfTextInputProcessorEx`, `ITfKeyEventSink`, `ITfCompositionSink`, `ITfThreadMgrEventSink`, `ITfDisplayAttributeProvider`, `ITfFnConfigure`), holds zero dictionary/SQLite state, performs zero disk writes, and forwards key events to `pinyin_server.exe` over a per-user Named Pipe with a strict `50 ms` fail-open timeout.
2. **`pinyin_server.exe` (Per-User Unprivileged Host Process, `x86_64`):** A single process per logged-in user hosting the Pinyin conversion engine, mmap base lexicon, SQLite user lexicon, and native Win32/Direct2D floating candidate bar.
3. **`pinyin_ctl.exe`:** Unprivileged settings/status/import CLI & UI, with explicit UAC elevation solely for `install` and `uninstall`.

## Consequences

- **Positive:**
  - Works natively in the Windows 11 language bar across 64-bit, 32-bit, UWP/AppContainer, and elevated apps.
  - Only **one** copy of the base lexicon, SQLite connection, and UI host exists in memory regardless of how many apps are open (directly avoiding the commit-memory pressure seen on the user's PC).
  - AppContainer apps communicate cleanly with the per-user Named Pipe without needing filesystem write access to `%LOCALAPPDATA%`.
  - If `pinyin_server.exe` ever restarts or fails, `pinyin_tsf` fails open (`PassThrough`) so host applications never freeze or crash.
- **Negative / Trade-offs:**
  - Requires building and registering both `x86_64` and `i686` DLLs (`rustup target add i686-pc-windows-msvc`).
  - Adds a local IPC boundary (`TB-2`) that must be strictly ACL-hardened and bounded (`<= 64 KiB`, `50 ms` timeout).
  - Rust COM authoring with `windows-rs` requires strict `catch_unwind` discipline at every `extern "system"` FFI boundary so panics can never unwind into host applications.
