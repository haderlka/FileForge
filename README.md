# FileForge

A fast, flexible file manager for Windows, written in Rust.

```
cargo run --release
```

## Stack

| Concern | Choice | Why |
|---|---|---|
| UI | [egui](https://github.com/emilk/egui) via eframe (GPU, wgpu) | Immediate-mode, redraws only on input/changes (0% CPU idle), no DOM/webview, typical frame < 2 ms |
| Splits + tabs | [egui_dock](https://github.com/Adanos020/egui_dock) | Drag tabs anywhere, split any pane in any direction, tear-off windows |
| Terminal | ConPTY via `portable-pty` + `alacritty_terminal` VT emulator, drawn by egui | Real shells (PowerShell, cmd, Git Bash, WSL) like VS Code |
| File watching | `notify` (ReadDirectoryChangesW) | Outside changes appear instantly |
| Search | `ignore` parallel walker | Uses all cores |

## Features (v0.1)

* **Layouts**: 1 / 2 / 3 / 4 panes from the toolbar (Ctrl+Alt+1…4), or drag any tab to any edge to split freely. Every pane has tabs (`+` button, Ctrl+T, Ctrl+W).
* **View types**: Files, Preview (text / images / folder summary), Terminal (one entry per detected shell), Search.
* **Linked views**: give views the same link colour (🔗 button or right-click a tab). Linked views follow each other:
  * file view ↔ file view: same folder
  * file view ↔ terminal: `cd` in Git Bash/PowerShell/cmd moves the file view, navigating the file view `cd`s the shell (shells report their folder with the standard OSC 7 escape, injected via a prompt hook; your own prompt/profile is kept)
  * file view → preview: preview shows the selected file
  * search → file view: selecting a hit reveals it in the linked file view
* **Favorites** (☆ in a file view), **Recent** and **Frequent** (frecency) folders in the sidebar.
* **Robust to outside changes**: every visible folder is watched; reloads are debounced and keep the selection. If the current folder is deleted/renamed, the view walks up to the nearest existing parent instead of breaking.
* **No folder pollution**: nothing is ever written into folders you browse. All state is one file: `%APPDATA%\FileForge\config\state.json` (written atomically, only when something changed).
* File ops: open, rename (F2), new folder (Ctrl+Shift+N), delete to Recycle Bin (Del), copy/cut/paste (Ctrl+C/X/V, runs in background), copy path, show in Explorer, type-ahead, natural sort, Alt+←/→ history, Backspace = up, Ctrl+L = edit path.

## Search: is an index needed?

**For search inside a folder tree: no.** The parallel walker scans roughly 200k–1M entries per second on an SSD with a warm OS cache, and results stream in while it runs. Searching a project folder or your user folder feels instant.

**For "search my whole disk as I type" (like *Everything*): yes, you need an index.** A cold walk of a full drive (1–3 M files) takes several seconds and hits the disk. The plan, in this order:

1. **In-memory index, built in the background** on start-up and stored as one compact file under `%LOCALAPPDATA%\FileForge\index\` (local, not roaming; never inside your folders). Roughly 50–80 bytes per entry, so about 100 MB of RAM for 1.5 M files. Name queries over that take under 20 ms.
2. **Fast build from the NTFS MFT** (`FSCTL_ENUM_USN_DATA`): reads a whole drive's file list in about 1–3 s instead of a directory walk. This needs a volume handle, which needs admin rights. So either a small elevated helper service, or a fallback to the parallel walk when not elevated.
3. **Kept current from the USN change journal**, so the index stays correct even for changes made while FileForge wasn't running, with no rescan.

Steps 1 and 3 work without admin when they use the walker plus `ReadDirectoryChangesW`. Step 2 is what makes it as fast as Everything.

## Plugins

Each pane is a `View` created by a `ViewFactory` (`src/plugin.rs`). The built-in views use exactly that API. To add a view:

```rust
struct MyView;
impl View for MyView {
    fn kind(&self) -> &'static str { "my-view" }
    fn title(&self) -> String { "My view".into() }
    fn ui(&mut self, ui: &mut egui::Ui, cx: &mut ViewCtx<'_>) { /* draw */ }
    fn on_link(&mut self, ev: &LinkEvent) { /* react to linked views */ }
}
// + a ViewFactory, then: registry.register(Box::new(MyFactory));
```

Views talk only through `LinkEvent`s (`Navigate`, `Select`) and `ViewCtx` (open other views, status, favorites), so plugins stay decoupled.

Today plugins are compiled in (a crate plus one `register` line). The intended route for third-party plugins without recompiling is **WebAssembly** (wasmtime/extism): sandboxed, any language, and a stable ABI. They would get a small UI description API plus the same event bus. Native Rust `dylib` plugins aren't planned, because Rust has no stable ABI and egui types can't safely cross DLL boundaries.

## Layout

```
src/
  main.rs        window setup
  app.rs         toolbar, sidebar, dock, link bus, layout presets, persistence
  plugin.rs      View / ViewFactory / Registry / LinkEvent  ← the extension API
  config.rs      favorites, visit history (frecency), saved layout
  fsutil.rs      listing, formatting, path conversion, background copy/move/trash
  views/
    files.rs     file list
    preview.rs   preview
    terminal.rs  terminal + shell detection + OSC 7 cwd tracking
    search.rs    parallel name search
```

## Known gaps / next steps

* Copy/paste interop with Explorer uses paths as text (works for "Copy as path"); native `CF_HDROP` file clipboard and drag & drop to/from Explorer are next.
* Terminal: no mouse text selection yet (Ctrl+V paste works; Ctrl+C sends interrupt).
* Real Windows shell icons and thumbnails (currently emoji icons).
* The persistent whole-disk index described above.
