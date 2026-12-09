# TypeFlow audit and fix plan

Audit of `main` at `4c7efd7` (TypeFlow 0.2.3), 2026-12-08. No code was changed.

## 0. Architecture

- TypeFlow is a single-process Windows tray app written in Rust (`windows` 0.58, no other dependencies), plus a separate installer crate in `installer/`.
- **Main thread** (`win.rs`):
  - Owns the low-level keyboard and mouse hooks, the hint bubble, the suggestion list, the tray icon and every settings window.
  - The hook records each key with both readings (English and Persian, through `ToUnicodeEx`) in `State.run`, then posts messages to a hidden window. The window procedure makes the decisions and retypes text with `SendInput`.
- **Field watcher thread** (`fields.rs`):
  - Reads focus through WinEvent hooks, MSAA, IAccessible2 and UI Automation, and publishes a "confirmed safe" epoch.
  - The keyboard hook's gate is `fields::is_safe_for(foreground, control)`. Every other path checks `fields::is_safe()`.
- **Lexicon thread** (`detect.rs`) builds word-frequency maps and bigram models from `data/*.txt`. The wrong-layout decision runs on the main thread.
- **Spell thread** (`spell.rs`) runs a SymSpell-style index plus Windows `ISpellChecker`, and replies over channels.
- **Persistence:**
  - `settings.rs`: `%APPDATA%\TypeFlow\settings.ini` and the HKCU Run key.
  - `userwords.rs`: `%APPDATA%\TypeFlow\words.txt`.
- **Release:** a tag push runs `cargo test` and the release build in GitHub Actions. The app is signed through SignPath, packed into the installer, the installer is signed, then a release is published.

### What was run

| Check | Result |
|---|---|
| `cargo test --locked` (app, GNU toolchain) | **135 passed, 0 failed, 3 ignored** (2 preview/window tests, 1 explore) |
| `cargo clippy --all-targets --locked` (app) | 10 warnings, no errors. Two are `if` with identical blocks (`fields.rs:251`, `acceptkeys.rs:722`); both are intentional, not bugs |
| `cargo clippy --locked` (installer) | 1 warning (`useless_format`, `installer/src/main.rs:43`) |
| Installer tests | none exist |

The two main modules (`win.rs`, `fields.rs`) were reviewed line by line. The other modules were reviewed in parallel, and every finding kept below was checked against the code and its callers.

## 1. Summary

The privacy core is in good shape. Every key goes through one gate (`win.rs:582`) before `ToUnicodeEx` or the typing buffer, field checks fail closed, and the tests drive the same `on_key` path the real hook uses. **No path was found where a key from a secure field is translated, stored or logged.**

The main risks are elsewhere:
- **Release pipeline:** third-party actions are unpinned and run with a write token next to the signing step.
- **Data loss:** a failed read of `words.txt` turns into an empty list that is then saved over the file.
- **"Auto-correct when sure":** its 95% confidence is relative, so a lone candidate always scores 100%.
- **Privacy claims:** several README privacy statements have drifted from the code (CLAUDE.md rule 8).
- **Hook thread:** file I/O runs on the thread that hosts the hook, and Windows silently removes a hook that is too slow.

| Severity | Count |
|---|---|
| Critical | 0 |
| High | 3 |
| Medium | 10 |
| Low | 24 |

"(NC)" marks findings that need confirmation; the table says what would confirm them.

## 2. Findings

| ID | Severity | Category | Location | Problem | Impact | Suggested fix | Effort |
|----|----------|----------|----------|---------|--------|---------------|--------|
| H1 | High | Security (supply chain) | `.github/workflows/release.yml:17-20, 30-31, 57, 90, 120` | `permissions: contents: write` applies to the whole workflow. Actions are on mutable tags (`dtolnay/rust-toolchain@stable` is a branch). `checkout` keeps the token in `.git/config`. `cargo test` and build scripts run before signing. | A compromised action or tag can change `app/TypeFlow.exe` before SignPath signs it. The result is a signed, published release that reaches every user. | Pin actions to commit SHAs. Set `persist-credentials: false`. Give the build job `contents: read` and put publishing in its own job. Pin the toolchain in `rust-toolchain.toml`. | S |
| H2 | High | Bug (data loss) | `src/userwords.rs:249-253`, `:256-269` | `load()` treats any read error (access denied, sharing violation, offline redirected AppData) as "no file". A UTF-16 file parses to 0 words, and skipped lines or comments are not kept. | The next add, "Add to dictionary" or learned word saves the in-memory list over `words.txt`. All custom words are lost without warning. | Treat only `NotFound` as empty. On any other error, or when lines were skipped, block saving or back up to `words.txt.bak` first. Decode UTF-16 BOMs and keep unknown lines. | S-M |
| H3 | High | Bug (logic) | `src/spell.rs:334-343`, `src/win.rs:1120` | Confidence is a softmax over the surviving candidates only. There is no "keep as typed" alternative and no absolute floor, so a single candidate always gets 1.0. | With "Auto-correct when sure" on (opt-in), a valid word missing from both dictionaries (a name or jargon) that has one near neighbour is replaced automatically. | Add a "keep as typed" pseudo-candidate to the denominator. For automatic replacement, require a minimum top score and edit distance 1. | S-M |
| M1 | Medium | Privacy claims (rule 8) | `README.md:261-279` vs code | (a) It says browsers are rechecked every "tenth of a second", but `POLL_MS` is 250 (`fields.rs:55`; it was 100 when the text was written). (b) It says keys are kept "only for the words currently being checked", but `run` holds up to 400 keys (`win.rs:744`). (c) Up to 500 rejected words stay in memory for the session (`userwords.rs:176-187`). (d) `suggest::hide()` leaves the last suggestions in `VIEW.items` (`suggest.rs:209`). (e) The uninstaller says "settings are kept" but `words.txt` (typed text) stays too (`installer/src/main.rs:272`). | The published privacy statement is inaccurate, which CLAUDE.md rule 8 forbids. | Correct the README and the uninstall text. Clear `VIEW.items` in `hide()`. Decide whether to shrink `run` (see Open questions). | S |
| M2 | Medium | Tests (rule 7) | `src/win.rs:1076-1089` (`request_spelling`), `:1221-1228` (`learn_rejection`) | Both are gated by `fields::is_safe()`, but neither has a test with `set_safe_for_test(Some(false))`. `userwords::save()` always writes the real `%APPDATA%`, so a regression in the AddWord test (`win.rs:2649`) would overwrite the developer's own list. | A future change can break the gate on the two paths that feed the spell thread and the disk, and no test will fail. | Add both tests. Make the userwords and settings paths overridable under `#[cfg(test)]`. | S |
| M3 | Medium | Security / bug | `src/win.rs:1576` (`perform`) | Before `SendInput`, only `fields::is_safe()` (the epoch) is checked, not `is_safe_for(current foreground, current control)` as the hook gate does. The epoch changes only when the watcher thread handles the focus event, and that thread can be blocked in a cross-process accessibility call to a hung app. | A late spell reply, or auto-fix after focus was taken programmatically (a dialog or credential prompt popping up), can send backspaces and text into the new window. That deletes text there or types into a password box. | In `perform`, require `fields::is_safe_for(fg, focused_control(tid))` and that the foreground still equals `State.foreground`. | S |
| M4 | Medium | Reliability / perf | Hook on main thread `win.rs:2054`. Blocking I/O: `win.rs:1224/1625` (`userwords::save`), `win.rs:1765` and `acceptkeys.rs:472` (`settings::save`), `sounds.rs:659` (`is_file()` on every paint), `win.rs:1403` (`PlaySoundW` of a custom path) | File I/O, including possibly UNC or offline paths, runs on the thread that services `WH_KEYBOARD_LL`. Nothing detects whether the hook is still installed. | Slow AppData, AV scanning or a custom sound on a network share make system-wide typing lag. Past `LowLevelHooksTimeout`, Windows silently unhooks TypeFlow and it stops working until restarted. (Privacy still fails closed.) | Move both hooks to a dedicated thread with its own message loop (preferred), or move all saving to a writer thread. Cache custom-sound validity. Add a health check that re-installs the hook. | M |
| M5 | Medium | Bug (data loss) | `src/settings.rs:541-545`, `:553` | `fs::write` truncates the file before writing. Any read error or non-UTF-8 file falls back to defaults. A UTF-8 BOM breaks the first key. | After a crash mid-write, the next start uses defaults. That **re-enables Start with Windows** (`win.rs:1984`) and loses accept keys and custom sounds. | Write to a temp file, flush, then `MoveFileExW(REPLACE_EXISTING \| WRITE_THROUGH)`. Strip the BOM. Back up an unreadable file before overwriting it. | S |
| M6 | Medium | Security (hardening) | `installer/src/main.rs:251`, `:293` | `Command::new("powershell.exe")` / `("cmd.exe")` by bare name. On Windows, Rust searches the exe's own folder first, which is usually Downloads. Inside cmd, `ping` is resolved from `%TEMP%` first. | A planted `powershell.exe` in Downloads runs from the signed installer when the user clicks "add keyboard". It runs as the same user, but the signed binary lends it credibility. | Build absolute paths from `GetSystemDirectoryW`. | S |
| M7 | Medium | Security (hardening, NC) | `installer/src/main.rs:37`, `installer/build.rs` | No `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` and no `/DEPENDENTLOADFLAG:0x800`. | The classic attack where an installer in Downloads loads a planted DLL. **Confirm** with Process Monitor (NAME NOT FOUND in the download folder). | Call `SetDefaultDllDirectories` first. Add the linker flag for MSVC builds. | S |
| M8 | Medium | Bug | `installer/src/main.rs:293-300` | The cleanup `cmd` waits about 2 s and then runs `rmdir`, while `uninstall.exe` is still running because the "was removed" MessageBox is open. | A normal interactive uninstall leaves `%LOCALAPPDATA%\Programs\TypeFlow\uninstall.exe`, and the Apps entry is already gone. | Show the message before spawning the cleanup, or have the cleanup wait for the PID. `MoveFileExW(DELAY_UNTIL_REBOOT)` as a fallback. | S |
| M9 | Medium | Bug (logic, NC) | `src/detect.rs:332-348`, `src/win.rs:849, 869-870` | A `Sure` verdict on the last word is applied to the whole phrase. Earlier words whose evidence is between `CLEARLY_OWN` and 0 (leaning toward the typed language) are auto-converted too. | With "Auto-fix when sure" on, short real words before a wrong-layout word get retyped. **Confirm** with mixed sentences in the `explore` test. | For automatic fixes, extend only over words with evidence > 0. Otherwise downgrade to `Unsure`. | S |
| M10 | Medium | Bug (NC) | `src/win.rs:1199` and `:914` (backspace count = keys in `run`) | Retyping assumes the field contains exactly what was recorded. Inline autocomplete (browser address bars, search boxes on the idle check) or selected text makes the first Backspace delete the selection instead of a character. | Auto-fix or auto-correct leaves a stray character or deletes the wrong text. **Confirm** in the Chrome omnibox with auto-fix on. | Skip auto-fix in combo boxes and address bars (UIA ComboBox / `ROLE_TEXT` under browser chrome), or require a caret check before retyping. | M |
| L1 | Low | Rule 6 strictness | `src/win.rs:760-780`, `:1263-1266` | `on_key_up` runs before the gate. It compares secure-field key-ups with `swallowed_vks` and `tap_down`, and the tap path uses `is_safe()` instead of `is_safe_for`. Nothing is stored. | Not a leak, but rule 6 says a secure-field key is passed on and nothing else is done with it. | Apply the same gate to key-up (still release keys that were swallowed earlier). Add a test. | S |
| L2 | Low | Rule 5 (NC) | `src/fields.rs:661-666` | It reads the whole IAccessible2 attribute string. Besides `text-input-type` and `class`, Chromium may put `placeholder`, `id` and similar values there. | It reads more than the field's type, although nothing is kept. **Confirm** by dumping the attributes of a Chrome input during testing. | Parse only the keys that are needed and drop the BSTR immediately (this already happens). Note it in CLAUDE.md as an accepted exception, or switch to `get_attribute`-style queries. | S |
| L3 | Low | Bug | `src/win.rs:349-381` | The `SendInput` return value is ignored. Held modifiers are released with key-ups and never pressed again. | When the input is blocked (UIPI, elevated target), `run` and the layout state think the conversion happened. A held Shift stops being reported. | Check the count. On failure, reset and don't switch the layout. | S |
| L4 | Low | UI | `src/win.rs:1424`, `src/tray.rs:275`, `src/sounds.rs:377-380` | Fonts and icons are sized for the system DPI in a per-monitor-v2 process. Two HICONs set with `WM_SETICON` are never destroyed. | The hint is too small or too large on mixed-DPI setups; icons are blurry. | Cache fonts per DPI and use `GetSystemMetricsForDpi`. | S |
| L5 | Low | Bug | `src/settings.rs:288, 365, 502` | An accept key on the comma key is saved as `Ctrl+,` in a comma-separated list. | It is lost on restart. | Label it `Comma`, or change the separator. | S |
| L6 | Low | Perf | `src/spell.rs:523-541` | The unbounded job queue processes every queued `Check`, even outdated ones. | Wasted work after the engine finishes building. Typed words wait in the queue longer than needed. | Drain the queue with `try_recv` and keep only the newest `Check`. | S |
| L7 | Low | Reliability | `src/detect.rs:127-134` | `WARMING` is set before spawning, and a spawn failure or a panic in the build is ignored. | `is_ready()` never turns true, and layout hints stay off for the whole session without any sign. | Reset the flag when it fails. Log the error in debug builds. | S |
| L8 | Low | UI | `src/acceptkeys.rs:642-675` | `WM_KEYDOWN`/`WM_SYSKEYDOWN` always return 0. | Alt+F4, Alt+Space and F10 don't work in that window. | Fall through to `DefWindowProcW` when not recording. | S |
| L9 | Low | UX bug | `src/acceptkeys.rs:144`, `src/settings.rs:168-187` | Ctrl+C, Ctrl+V, Ctrl+Z, Ctrl+A and Enter can be recorded as accept keys. | While a popup is open they are swallowed (`win.rs:609/614`). Paste or newline is lost, and Ctrl+Z accepts instead of undoing. | Refuse them, or warn, in `validate`. | S |
| L10 | Low | UX bug | `src/win.rs:1622-1628` | `spell_target` lets through words that `parse_word` rejects (several apostrophes, more than 32 letters). | "Add to dictionary" closes the list and adds nothing, with no message. | Use the same rules in both places, or show an error. | S |
| L11 | Low | Reliability | `src/userwords.rs:263` | No `sync_all` before the rename. | A power loss can leave a 0-byte file, which then combines with H2. | `File::create` → `write_all` → `sync_all` → rename. | S |
| L12 | Low | Maintainability / bug | `detect.rs:162-176`, `userwords.rs:85-89`, `win.rs:1028-1033`, `spell.rs:179` | Four different sets of rules for trimming and cleaning a word. | A word learned from `.foo` is stored as `foo`, but detect looks up `.foo`, so the hint keeps coming back. | One shared `lookup_key` used everywhere. | M |
| L13 | Low | Perf (memory) | `src/spell.rs:290-295`, `src/detect.rs:137-144` | The word lists are parsed twice. Both language indexes (~3M pairs) are built even when only one is enabled. The lexicons are never freed. | Tens of MB of resident memory that isn't needed. | Share one parsed table and build only the enabled languages. | M |
| L14 | Low | Bug (NC) | `src/spell.rs:314, 385` | The Windows spellchecker is asked about lowercased words. | Proper nouns ("Monday") are probably rejected, so they are never offered. **Confirm** by calling `ISpellChecker::Check(L"monday")`. | Also try the capitalized form. | S |
| L15 | Low | Reliability | `installer/src/main.rs:96-111, 148-161` | The exe is written in place without a temp file. `close_running` waits for the window to go, not the process. | An interrupted update leaves a corrupt exe. The new app may start while the old one still holds the mutex, show "already running" and exit (NC). | Write to `.new` and rename. Wait on the process handle. | S |
| L16 | Low | Security | `installer/src/main.rs:111` | An elevated setup starts the app elevated. | The keyboard hook runs as admin, and later non-elevated updates can't close it because of UIPI. | Start the app with the shell's token, or warn. | S |
| L17 | Low | Bug | `installer/src/main.rs:284-300` | A failure to delete the exe is ignored, and "removed" is shown anyway. | The registry entries are gone but the files remain. | Report the error. | S |
| L18 | Low | UI | `src/sounds.rs:331-338, 571-576` | The window is taller than a 1366×768 work area at 125% scaling. It may also be scaled twice when it moves to a monitor with another DPI (NC). | The last card is cut off. | Reuse panel's `fit_dpi`. Ignore `WM_DPICHANGED` while positioning. | S |
| L19 | Low | Docs | `README.md` (the "More options are constants…" line) | It names `RCTRL_TAP` and `TAB_ACCEPTS`, which no longer exist; accept keys are now settings. | Misleads anyone building from source. | Update the list. | S |
| L20 | Low | Maintainability | `detect.rs:230-234`; `suggest.rs`, `words.rs`, `acceptkeys.rs`, `panel.rs`, `sounds.rs` | `Verdict.replacement/target` are only used by tests. DPI, font, DIB-paint and hit-test helpers are copied across 5 windows. 11 clippy warnings. | Fixes have to be made 5 times. | Extract a shared `ui` module. Fix the clippy warnings. | M |
| L21 | Low | Reliability | `src/words.rs:223-226`, `src/acceptkeys.rs:330-333` | `owns()` takes `RefCell::borrow_mut` from inside the hook. No path that triggers it exists today. | If one ever does, the panic inside an `extern "system"` hook aborts the process. | Keep the window handle in a `Cell`/atomic. | S |
| L22 | Low | Bug (NC) | `src/win.rs:1401-1407` | With `SND_ASYNC`, `PlaySoundW` probably returns TRUE before opening the file, so the fallback to the built-in sound never runs. | A missing custom file plays nothing. **Confirm**: delete the file, then press Play. | Load the file into memory once (with a size cap, off the hook thread) and play it with `SND_MEMORY`. | S |
| L23 | Low | Perf | `src/fields.rs:361-369`, `:748` | While a browser is in front, a full cross-process accessibility check runs every 250 ms. In a field that isn't safe, it also posts `WM_APP_FIELD` every time. | Constant background CPU and wakeups. | Post only when something changed. Poll only after recent typing. | S |
| L24 | Low | Privacy claims (NC) | `src/spell.rs:434-450` | `ISpellCheckerFactory` may route to a third-party spellcheck provider. | Typed words could reach a non-Windows DLL, while the README says "the spellchecker built into Windows". **Confirm** under `HKLM\SOFTWARE\Microsoft\Spelling`. | Accept only the built-in provider, or reword the README. | S |

### Write-ups for High findings

**H1: release pipeline can be hijacked before signing.**
```yaml
permissions:
  contents: write
...
      - uses: dtolnay/rust-toolchain@stable
      - name: Test
        run: cargo test --locked
```
- **Why it's wrong:**
  - Every step runs with a token that can push and edit releases, and `checkout` leaves that token on disk.
  - Third-party actions are referenced by mutable tags, and `@stable` is a branch.
  - The unsigned exe goes to SignPath from this same job, so anything that changes `app/TypeFlow.exe` gets a trusted signature. For a program that hooks every keystroke, that is the worst possible supply-chain outcome.
- **Proposed fix:**
  1. Pin every `uses:` to a full commit SHA, and let Dependabot keep the pins up to date.
  2. Set `permissions: contents: read` at the top. Move "Publish release" into a second job with `needs: build` and `contents: write` that only downloads artifacts.
  3. Set `persist-credentials: false` on checkout.
  4. Add `rust-toolchain.toml` with a fixed version.
  5. Optionally fail when the tag doesn't match the `Cargo.toml` version.

**H2: a failed read of `words.txt` erases the user's list on the next save.**
```rust
pub fn load() {
    let Some(bytes) = path().and_then(|p| std::fs::read(p).ok()) else { return };
    let words = UserWords::parse(&String::from_utf8_lossy(&bytes));
```
- **Why it's wrong:**
  - `.ok()` turns every error into "there is no file".
  - At sign-in, OneDrive, a roaming profile or antivirus commonly holds the file briefly. TypeFlow starts from the Run key at exactly that moment.
  - The first add or learned word then calls `save()`, which atomically replaces the real file with the empty in-memory list. The atomic rename makes the loss certain instead of preventing it.
- **Proposed fix:**
  1. Match `ErrorKind::NotFound` only. For other errors, retry briefly, then set `LOAD_FAILED` so `save()` refuses to run (or first copies the original to `words.txt.bak`).
  2. Detect UTF-16 BOMs.
  3. Keep comment and unknown lines and write them back.
  4. Add tests for all three cases.

**H3: "Auto-correct when sure" is sure by construction when there is only one candidate.**
```rust
let total: f32 = kept.iter().map(|c| 10f32.powf(c.score - top)).sum();
... confidence: 10f32.powf(c.score - top) / total,
```
- **Why it's wrong:**
  - The confidence measures how much better the best candidate is than the other candidates. It doesn't measure how likely it is that the typed word was wrong.
  - If only one dictionary word survives, its confidence is 1.0 whatever its score (for example a rare word two edits away).
  - The typed word reaches this point only because it wasn't in the list or in Windows' dictionary. That is true of most names, product names and jargon.
- **Proposed fix:**
  - Add a "keep as typed" term to `total`, scored from the typed word's bigram plausibility (or a fixed prior around zipf 2).
  - For automatic replacement, also require `edits == 1` and a minimum absolute top score.
  - Keep the displayed list unchanged, so only the automatic path gets stricter.
  - Add tests with valid out-of-vocabulary tokens.

## 3. Fix plan

### Phase 1: Critical and security fixes
**Covers:** H1, M3, M1, M2, M6, M7, L1.

1. **H1** (CI hardening): independent; do it first.
   - Risk: a wrong SHA pin breaks the release.
   - Verify: run the workflow with `workflow_dispatch` (it uses test-signing) and check that the release job is the only one with write access.
2. **M3** (`perform` checks `is_safe_for` and the foreground).
   - Risk: a check that is too strict could block valid conversions. The hook already uses the same check, so this risk is low.
   - Verify:
     - A unit test where `perform` sees a changed foreground and sends nothing (factor the check into a pure function).
     - Manually: trigger auto-correct, then open a dialog within the delay.
3. **L1** (gate key-ups). Do it together with M3 in `win.rs`.
   - Risk: a swallowed Tab key-up must still be swallowed after focus moves, so keep the `swallowed_vks` lookup but don't touch `tap_*`.
   - Verify: a test that sends a key-up in an unconfirmed field.
4. **M2** (tests for `request_spelling` and `learn_rejection`, plus test-only paths for userwords and settings).
   - Do this before Phase 2, because Phase 2 changes userwords.
   - Risk: none (tests only).
5. **M1** (README, uninstall text, clearing `suggest::VIEW`).
   - Do it last in this phase so it describes the final behaviour.
   - **Needs your decision:** see Open questions 1 and 2.
6. **M6, M7** (installer hardening).
   - Risk: low.
   - Verify: Process Monitor on the setup exe in Downloads, and test "add keyboard" on a machine without the Persian layout.

### Phase 2: Bugs and reliability
**Covers:** H2, H3, M4, M5, M8, M9, M10, L3, L7, L11, L15, L16, L17, L21, L22, L14, L24.

**Order and dependencies:**
1. **H2 + L11** (userwords load and save), then **M5** (the same pattern for settings).
   - Use one shared `atomic_write` helper for both.
   - Risk: medium; the code touches user data.
   - Verify: tests for a locked or unreadable file (no save happens), a UTF-16 file, and keeping comments. Manually: hold `words.txt` open, start TypeFlow and add a word.
2. **H3** (auto-correct confidence), then **M9** (phrase auto-fix).
   - Both change when TypeFlow edits text by itself.
   - Risk: fewer automatic fixes, which is the intended direction.
   - Verify: extend the `spell.rs` and `detect.rs` tests with out-of-vocabulary words and mixed phrases.
   - **Needs your decision:** Open question 3.
3. **M4** (hook thread).
   - Preferred: move both LL hooks to a dedicated thread that only calls `on_key` and posts messages. `State` then has to move to that thread or behind a lock, so this is the largest change in the plan.
   - Minimum alternative: move all saving to a writer thread, cache custom-sound validity, and add a timer that checks the hook is alive and re-installs it.
   - Depends on step 1 (the shared save helper).
   - Risk: high if the hook thread is moved (threading in `win.rs`).
   - Verify: all `win.rs` gate tests, plus a manual test with a custom sound on an unreachable UNC path while typing.
   - **Needs your decision:** Open question 4.
4. **L22** together with M4 (load custom sounds into memory).
5. **M10** (no auto-retype in autocomplete boxes).
   - Needs the confirmation test first.
   - Risk: medium (field classification).
6. **L3, L7, L21:** small and independent.
7. **Installer:** **M8, L15, L16, L17.**
   - Verify: manual install, update while running, and interactive and `/S` uninstall on a clean VM.
8. **L14, L24:** confirm first, then fix or reword.

### Phase 3: Performance
**Covers:** L6, L13, L23.
1. **L6** (coalesce spell jobs): trivial. Verify with the existing spell tests.
2. **L23** (post only when something changed; poll only while typing is active). Risk: a slower recheck widens the documented script-focus window, so if you change the interval, keep the README number in sync (M1).
3. **L13** (share the parsed word tables; build only the enabled languages). Risk: medium, because it touches both engines. Verify that private bytes drop, using Task Manager, and that all tests still pass.

### Phase 4: Refactoring and cleanup
**Covers:** L12, L20, L4, L18, L5, L8, L9, L10, L19.
1. **L12** (one shared `lookup_key`). Do it before L20 because it changes behaviour. Verify with learning tests that use punctuated words.
2. **L20** (shared UI module for the 5 custom-drawn windows; fix clippy). Pure refactor. Check visually with the `previews` test and by opening each window.
3. **L4, L18** (DPI) after L20, so they are fixed in one place.
4. **L5, L8, L9, L10, L19:** independent and small.

## 4. Quick wins
Each takes under an hour and has little risk:
- **M1:**
  - Change "a tenth of a second" to "a quarter of a second" (or set `POLL_MS` back to 100).
  - Clear `VIEW.items` in `suggest::hide()`.
  - Make the uninstall prompt say that custom words stay too.
- **L19:** fix the README constants list.
- **M3:** use `is_safe_for` in `perform`.
- **M6:** absolute System32 paths in the installer.
- **M8:** show the "removed" message before starting the cleanup.
- **L5:** comma label.
- **L6:** coalesce spell jobs.
- **L7:** reset `WARMING` on failure.
- **L8:** `DefWindowProcW` fallthrough in the accept-keys window.
- **H2, part one:** treat only `NotFound` as an empty list. That alone stops the silent wipe.
- **M2:** the two missing gate tests.

## 5. Open questions
1. **How much typed text may be held, and for how long?**
   - `run` keeps up to 400 keys so that the hint can grow and a correction can retype what came after it. Only the last 5 words plus the current word are actually needed.
   - Should the buffer be cut to that (the safest option for privacy), or should the README describe 400 keys?
2. **Should uninstall offer to delete `%APPDATA%\TypeFlow`** (settings and custom or learned words)? Right now it keeps everything and says only "settings".
3. **Auto-correct when sure:** do you want stricter rules (one edit, an absolute score floor, a "keep as typed" alternative)? They will fire noticeably less often. The other option is to keep the current behaviour and relabel the percentage as relative.
4. **Hook thread:** are you open to moving the hooks off the UI thread (the robust fix for M4, but a larger change), or do you prefer the smaller fix of writer thread plus hook health check?
5. **IAccessible2 attributes (L2):** is reading the whole attribute string acceptable under rule 5, given that only `text-input-type` and `class` are used and nothing is kept? Or should this become an explicit exception in CLAUDE.md?
6. **Browser recheck interval:** 250 ms was presumably raised from 100 ms for CPU reasons. Which matters more to you, the shorter privacy window or lower background CPU?
7. **Untracked files (answered below):** `AGENTS.md` duplicates `CLAUDE.md`. Do you intend to commit it, and should the two be kept in sync (or should one point to the other)?

## 6. Decisions (2026-12-09)

| Question | Decision | Status |
|---|---|---|
| 1. Typing buffer | Keep up to 400 keys and describe that. | Done in Phase 1 (README Privacy). |
| 2. Uninstall data | Offer to delete `%APPDATA%\TypeFlow`. | Goes into the new Inno Setup uninstaller. |
| 3. Auto-correct when sure | Keep the current behaviour; say that the percentage is relative. | README Auto-correct section reworded; H3 closed as accepted behaviour. |
| 4. Hook thread | Larger change: move both hooks to a dedicated thread. | Phase 2 (M4). |
| 5. IAccessible2 attributes | An explicit exception to rule 5. | Added to CLAUDE.md / AGENTS.md; L2 closed. |
| 6. Browser recheck | Privacy first: `POLL_MS` back to 100. | Done; README says a tenth of a second again. L23 stays open (post only on change). |
| 7. AGENTS.md | Commit it, kept identical to CLAUDE.md. | Done. |

The installer is to become a standard Inno Setup wizard that asks whether to install for the current user (no admin) or for all users (Program Files, admin).

**Installer (2026-12-09):** the Rust installer is replaced by an Inno Setup wizard (`installer/TypeFlow.iss`). That closes M6, M7, M8, L15, L16 and L17: setup starts nothing by bare name and has no self-deleting cleanup. It starts TypeFlow as the signed-in user (`runasoriginaluser`), and Inno handles file replacement and uninstall. In CI the Inno compiler is downloaded and checked against a pinned SHA-256.

## 7. Progress

### Phase 2 (done)

| Finding | What changed |
|---|---|
| H2, L11 | `files.rs`: `read_text` tells "no file" apart from "couldn't read" (retries a locked file, reads UTF-8 with or without BOM and UTF-16), and `write_atomic` writes a temp file, syncs it, then renames. `words.txt` lines TypeFlow doesn't understand are kept. If the list couldn't be read, saving reads it again and merges, or saves nothing. |
| M5 | `settings.ini` is written the same way. If it couldn't be read, it is backed up to `settings.ini.bak` before the first save, and Start with Windows is left alone. |
| M4 | Both hooks run on their own thread (`typeflow-hooks`); `State` is behind a mutex that neither thread holds while waiting on the other. Every 5 seconds the window thread compares the last input time with what the hooks last saw, and has them put back if Windows dropped them. |
| L21 | The four `owns()` / `is_panel()` checks are replaced by one check that the window belongs to this process, which works from any thread. |
| M9 | A `Sure` verdict only covers earlier words that also lean toward the other layout; otherwise the phrase is `Unsure` (a hint, never an auto-fix). |
| M10 | The field check also records whether a control may be retyped on its own. Controls with a popup (MSAA has-popup state), `search` and `url` inputs, combo boxes and the browser's own bars get a hint or the list instead of an automatic fix. Only role, state and input type are read. |
| L3 | A `SendInput` that Windows didn't fully take drops the typed text and skips the layout switch. Held modifiers are still not pressed again: a re-press can leave a key stuck down if it's released at that moment, which is worse than the current glitch. |
| L7 | A failed build of the word lists clears the warming flag; after 3 failures TypeFlow stops trying for the session. |
| L14 | A word the Windows spellchecker rejects in lowercase is asked about once more, capitalized. |
| L22 | Custom sounds are read once (up to 2 MB, must be a WAV) and played from memory, so a missing or broken file really falls back to the built-in sound. |
| L24 | Confirmed: no third-party provider is registered on the test PC, but one could be. The README now says the Windows spelling service hands words to the installed spellchecker. |
| H3, M8, L15-L17 | Closed earlier (decision 3, and the Inno Setup installer). |

### Phase 3 (done)

| Finding | What changed |
|---|---|
| L6 | The spelling thread takes everything waiting in its queue at once and checks only the newest word (older answers were already ignored). |
| L13 | Only the languages with auto-correct on get the full typo index. The other language keeps a light index (its sorted word list, no deletion table), used only to see whether a word was typed in the wrong layout; it finds one-edit words by trying each edit, with the same results (tested). Turning a language on upgrades its index. Not done: sharing one parsed table between `detect.rs` and `spell.rs`, since the two keep different data. The memory saved was not measured. |
| L23 | The field watcher posts `WM_APP_FIELD` only when something changed (field entered or moved, safe turned on or off). Polling stays at 100 ms (decision 6). Each poll is also cheaper now: it rechecks the element the last full check found, if no focus event came, the windows are the same and the element and its web view still have focus. It still reads the field's type every time, and a full check runs at least every tenth poll. With an Electron app in front, CPU went from 0.78 to about 0.31 s per 10 s. |

### Phase 4 (done)

| Finding | What changed |
|---|---|
| L12 | One rule for the punctuation around a word (`mapping::is_word_edge` / `trim_word`) and one comparison key (`mapping::word_key`), used by the layout check, spelling, learning and the custom words list. A word learned from `.foo` is now found when `.foo` is typed again (tested). |
| L10 | Spelling only flags words that "Add to dictionary" can add (no more silent refusals for words with several apostrophes or over 32 letters). |
| L5 | The comma key is saved as `Comma`, so `Ctrl+Comma` survives a restart; `Ctrl+,` is still read. |
| L9 | Enter and Ctrl+A/C/V/X/Y/Z (with or without Shift) are refused as accept keys. |
| L8 | Keys the Accept keys window doesn't use go to `DefWindowProc`, so Alt+F4, Alt+Space and F10 work there. |
| L20 | New `ui.rs` holds the helpers the windows had copied (`px`, `handle`, `inside`, `client_size`, plus `fit_dpi`, `dpi_at`, `set_window_icons`). Clippy is clean (`cargo clippy --all-targets`). `Verdict.replacement/target` are kept: the detection tests check them. A larger shared drawing module was not attempted, since each window's fonts and layout differ. |
| L4 | The hint bubble's fonts follow the DPI of the monitor the caret is on. The Custom words and Sounds windows size their icons for their own DPI, set them again on a DPI change, and destroy the icons they replace. The tray icon stays at the system DPI, which is what the taskbar uses. |
| L18 | The Sounds window shrinks its scale until it fits the work area (shared `fit_dpi`, as the panel does), and ignores the DPI change its own positioning causes. |
| L19 | Done in Phase 1. |
