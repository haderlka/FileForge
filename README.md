# FileForge

A fast, flexible file manager for Windows, written in Rust.

**[Documentation and screenshots](https://haderlka.github.io/FileForge/)** · **[Download](https://github.com/haderlka/FileForge/releases/latest)** · **Source code:** [github.com/haderlka/FileForge](https://github.com/haderlka/FileForge)

If this app is useful to you, you can support its development:

[![Support this app](https://raw.githubusercontent.com/haderlka/FileForge/main/docs/support-button.png)](https://buymeacoffee.com/haderlka)

![FileForge with two folder views, a linked photo folder and a picture preview](https://raw.githubusercontent.com/haderlka/FileForge/main/docs/img/overview.png)

## Download

Grab the latest build from the repository's **Releases** page:

* `FileForge-vX.Y.Z-windows-x64.zip`: the app plus README
* `FileForge-vX.Y.Z-windows-x64.exe`: just the single executable (no installer needed)
* `SHA256SUMS.txt`: checksums (`sha256sum -c SHA256SUMS.txt`)

Builds are unsigned for now, so Windows SmartScreen may warn on first start ("More info" → "Run anyway").

## Building from source

```
cargo run --release
```

Needs the stable Rust toolchain (MSVC) on Windows 10/11.

## Releasing

Every push to `main` and every pull request runs **CI** (`.github/workflows/ci.yml`): format check, clippy with warnings as errors, tests and a release build. The built `.exe` is attached to the run as an artifact for 14 days.

To publish a release:

1. Bump `version` in `Cargo.toml` (e.g. `0.2.0`), then run `cargo build` so `Cargo.lock` updates too.
2. Commit, then tag and push:
   ```
   git tag v0.2.0
   git push origin main v0.2.0
   ```
3. The **Release** workflow (`.github/workflows/release.yml`) checks that the tag matches `Cargo.toml`, runs the tests, and builds. It then publishes a GitHub Release with the zip, the exe, checksums and auto-generated release notes from the commits and PRs since the last tag. Tags with a suffix (`v0.3.0-beta.1`) are marked as pre-releases.

If the tag and `Cargo.toml` disagree, the release fails before building. Delete the tag (`git push --delete origin v0.2.0`), fix the version and tag again.

## Stack

| Concern | Choice | Why |
|---|---|---|
| UI | [egui](https://github.com/emilk/egui) via eframe (GPU, wgpu) | Immediate-mode, redraws only on input/changes (0% CPU idle), no DOM/webview, typical frame < 2 ms |
| Splits + tabs | [egui_dock](https://github.com/Adanos020/egui_dock) | Drag tabs anywhere, split any pane in any direction, tear-off windows |
| Terminal | ConPTY via `portable-pty` + `alacritty_terminal` VT emulator, drawn by egui | Real shells (PowerShell, cmd, Git Bash, WSL) like VS Code |
| File watching | `notify` (ReadDirectoryChangesW) | Outside changes appear instantly |
| Search | `ignore` parallel walker | Uses all cores |
| Zip files | [`zip`](https://github.com/zip-rs/zip2) (reading only, Deflate/Deflate64) | The standard Rust zip reader; extraction checks every entry name |
| Shell | Windows shell APIs via the `windows` crate | Explorer's right-click menu (`IContextMenu`), admin retries (`IFileOperation`), `CopyFileExW` with progress, drives and network shares |

## Features

* **Layouts**: 1 / 2 / 3 / 4 panes from **FileForge ▾ → Layout** (Ctrl+Alt+1…4), or drag any tab to any edge to split freely. Every pane has tabs (`+` button, Ctrl+T, Ctrl+W).
* **View types**: Files, Preview (text, rendered Markdown, PDF, images, folder summary), Terminal (one entry per detected shell), Search.
* **Preview**: pictures with zoom (mouse wheel), pan (drag), Fit / 1:1 and double-click to toggle. Photos are turned upright, and besides PNG, JPEG, GIF, BMP, WebP and ICO it shows everything Windows' own decoders can: TIFF, HEIC/HEIF, AVIF, JPEG XR and camera RAW (HEIC/AVIF need Microsoft's free Store extensions, which most PCs have). Markdown is rendered (`</>` shows the source). PDFs use the renderer built into Windows 10/11, so nothing extra is installed; only the pages on screen are rendered, so large PDFs open instantly.
* **Linked views**: give views the same link colour (🔗 button or right-click a tab). What a link does depends on the two views:
  * file view ↔ file view: no mirroring. Each is the other's target for **Copy to linked view** (Ctrl+Shift+C) and **Move to linked view** (Ctrl+Shift+M), also in the right-click menu. If several folder views share the colour, the one showing in its pane wins.
  * file view ↔ terminal: `cd` in Git Bash/PowerShell/cmd moves the file view, navigating the file view `cd`s the shell (shells report their folder with the standard OSC 7 escape, injected via a prompt hook; your own prompt/profile is kept)
  * file view → preview: preview shows the selected file
  * search → file view: selecting a hit reveals it in the linked file view
* **Undo** (Ctrl+Z in a file view, or **Undo …** in the folder's right-click menu): undoes copies, moves, renames, new files and folders, and deletes, one step at a time, across all views. Nothing is deleted for good along the way: deleted items come back from the Recycle Bin, undone copies and new items go to it, and files that a copy **replaced** were moved to the Recycle Bin first, so undo restores them too. Operations done with administrator rights (see below) are left to Explorer's own undo.
* **Progress window** for copies, moves, deletes and undo that take longer than half a second: bytes and files done, speed, time left, the current file, **Pause** and **Cancel** (stops after the current file; what is done so far can be undone). Copies use Windows' `CopyFileExW`, so attributes and dates are kept like in Explorer. A job that ends with problems stays in the window with its errors and, where it helps, **Retry with administrator rights** (hands the failed items to Windows' own copy engine, which asks for permission like Explorer) or, on network drives, which have no Recycle Bin, **Delete permanently…** (needs a second click).
* **Copy, cut and paste with other apps**: files copied or cut in FileForge can be pasted in Explorer, mail and chat apps, and the other way round. Paths copied as text ("Copy as path") can be pasted as files too. Items inside a zip can only be pasted within FileForge.
* **Explorer's right-click menu**: **Show more options** at the bottom of the right-click menu, or **Shift+right-click**, opens the real Windows menu for the selected items or the folder background, with *Open with*, *Send to*, *Properties* and whatever other programs added (7-Zip, Git, antivirus, …). Shift adds the extended entries like Explorer. *Rename* and *Delete* chosen there are done by FileForge, so they work in place and can be undone.
* **Zip files open like folders** (double-click or Enter; read-only, Deflate, Deflate64 and stored entries): browse them with the usual columns, preview and open files inside (they are extracted to `%TEMP%\FileForge\zip\` first), and copy, drag or **Extract here** to get items out; extracting can be undone. Renaming, deleting or adding inside a zip is refused with a hint. Entry names that are absolute or contain `..` are skipped, so an archive can't write outside the destination.
* **Network shares and long paths**: `\\server\share` paths work everywhere, `\\server` lists a computer's shared folders, and the parent of a share is its computer. Mapped network drives show in the sidebar with their share name, even while offline. Listing, watching and checking folders happen off the UI thread, so a slow or dead network drive never freezes the window. Paths longer than 260 characters work for listing, copying and moving (the exe is `longPathAware`; for other programs and the shell menu, turn on *Enable Win32 long paths* in Windows).
* **Permissions and errors in plain words**: a folder that can't be opened says why (no permission, network path not found, wrong network password, path too long, …) with **Try again**, **Parent folder** and **Open in Explorer** (which can ask for permission or a network sign-in). Failed operations name the reason the same way.
* **Favorites** (☆ in a file view; drag them in the sidebar to reorder), **Recent** and **Frequent** (frecency) folders in the sidebar.
* **Robust to outside changes**: every visible folder is watched; reloads are debounced and keep the selection. If the current folder is deleted/renamed, the view walks up to the nearest existing parent instead of breaking.
* **No folder pollution**: all state lives in `%APPDATA%\FileForge\config\` (written atomically, only when something changed). The one exception is tags, and only once you turn them on (see below).
* **Tags** (off by default, **Settings → Tags**): right-click files or folders → **Tags…** (or press Ctrl+Shift+T) to add or remove tags; they show in a Tags column and in the sidebar. Typing `#tax` in the filter box shows only items with that tag; clicking a tag in the sidebar (or `#tax` in a Search view) finds everything with it in the current folder and its subfolders, reading only the `.fileforge.json` files on the way. The sidebar list only grows by itself (it holds the tags FileForge has seen); right-click a tag there to **Rename…** it on every item in a folder and its subfolders, or **Refresh list from folder…** to rebuild the list from the tags actually used there. Both default to your user folder and are also under **Settings → Tags**. Tags are stored in a hidden `.fileforge.json` in each folder that has tagged items (a folder's own tags in a `.fileforge.json` inside that folder), so they travel with the files when you copy, move, zip or back up a folder, also to other drives, PCs or Linux. Renames, copies, moves and deletes done in FileForge keep it up to date; files that other programs rename within the same folder are recognized by size and date. Fields this version doesn't know are kept, so the file can hold more than tags later. To remove the files again, use **Settings → Tags → Delete Tag Files** or right-click a folder background → **Delete .fileforge.json files here…**: it lists what it found and asks first, then moves them to the Recycle Bin.
* **Drag and drop** between file views and onto folders: within the same drive it moves, across drives it copies (like Explorer). Hold Ctrl to copy or Shift to move; Esc cancels. A label next to the pointer says what will happen. If the destination already has items with the same names (when pasting, dropping or copying to the linked view), FileForge asks whether to **replace** them (folders are merged), **keep both** (the new ones get a name like “x - Copy.txt”) or **skip** them, or lets you **decide for each item**: compare both by size and date and tick which to keep (both = keep both).
* **New ▸** in the right-click menu: folder plus file types (by default text, Markdown, JSON, YAML, CSV, XML, HTML, CSS, JavaScript, Python, PowerShell, batch). The new item gets a free name and opens for renaming. Add, change, reorder or remove file types in **Settings → New File Types**: each one starts with its own text or is a copy of a template file you choose (e.g. an empty Word document). They are stored with the other settings in `state.json` (`new_file_types`).
* **Columns** like Explorer's details view: drag a column header to move it, right-click any header to show or hide columns (Name always stays). Click a header to sort. The arrangement is shared by all file views.
* File ops: open, rename, new folder, delete to Recycle Bin, copy/cut/paste (runs in background), copy path, show in Explorer, type-ahead, natural sort, back/forward history. All of them can be undone with Ctrl+Z.

## Settings & keyboard shortcuts

**Ctrl+,** (or the ⚙ button, or **FileForge ▾ → Settings**) opens the Settings page as a tab, like VS Code's settings editor: a search box on top, the sections on the left (Appearance, Sidebar, Files, Tags, Terminal, Startup, Keyboard Shortcuts, New File Types) and one scrolling list of settings. A bar on the left marks settings that differ from the default; ⟲ resets them. Changes apply immediately. Two files, both in `%APPDATA%\FileForge\config\`:

* `state.json`: favorites, recent/frequent history, settings (including the New ▸ file types), window placement and the open views/tabs (restored on the next start).
* `shortcuts.json`: key bindings. Edit them in **Settings → Keyboard Shortcuts** (click `+`, press the keys) or by hand. Changes to the file are picked up while the app runs. An action left out keeps its default; an empty list (`"refresh": []`) disables it.

| Action | Default | | Action | Default |
|---|---|---|---|---|
| New file tab | Ctrl+T | | Open selected | Enter |
| Close tab | Ctrl+W | | Back / Forward | Alt+Left / Alt+Right |
| New terminal | Ctrl+` | | Parent folder | Backspace, Alt+Up |
| New search | Ctrl+Shift+F | | Refresh | F5 |
| Layout 1–4 panes | Ctrl+Alt+1…4 | | Rename | F2 |
| Open settings | Ctrl+, | | Delete (Recycle Bin) | Delete |
| | | | Undo last file operation | Ctrl+Z |
| | | | Select all | Ctrl+A |
| | | | Edit path | Ctrl+L |
| | | | New folder | Ctrl+Shift+N |
| | | | Tags of selected items (when tags are on) | Ctrl+Shift+T |
| | | | Copy to linked view | Ctrl+Shift+C |
| | | | Move to linked view | Ctrl+Shift+M |

App-wide shortcuts with only Ctrl (or Alt) apply when no text field or terminal has keyboard focus, so Ctrl+W still deletes a word in bash. **Ctrl+Shift** shortcuts work everywhere. Copy/Cut/Paste (Ctrl+C/X/V) and arrow-key navigation are fixed.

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
    fn on_link(&mut self, from_kind: &str, ev: &LinkEvent) { /* react to linked views */ }
}
// + a ViewFactory, then: registry.register(Box::new(MyFactory));
```

Views talk only through `LinkEvent`s (`Navigate`, `Select`, delivered with the sender's kind so each view decides what a link means for it) and `ViewCtx` (open other views, status, favorites, linked folders), so plugins stay decoupled. Files dragged inside the app carry a `FileDrag` payload any view can accept.

Today plugins are compiled in (a crate plus one `register` line). The intended route for third-party plugins without recompiling is **WebAssembly** (wasmtime/extism): sandboxed, any language, and a stable ABI. They would get a small UI description API plus the same event bus. Native Rust `dylib` plugins aren't planned, because Rust has no stable ABI and egui types can't safely cross DLL boundaries.

## Layout

```
src/
  main.rs        window setup
  app.rs         toolbar, sidebar, dock, link bus, layout presets, persistence
  plugin.rs      View / ViewFactory / Registry / LinkEvent  ← the extension API
  config.rs      favorites, visit history (frecency), settings, window, saved layout
  settings_page.rs  the Settings tab (search, sections, reset to default)
  shortcuts.rs   configurable key bindings + their settings section
  new_types_editor.rs  settings section for the New ▸ file types
  meta.rs        per-folder .fileforge.json (tags), kept in step with file operations
  fsutil.rs      listing, formatting, paths (network, long), background copy/move/trash
  clip.rs        files on the system clipboard (copy, cut and paste with other apps)
  jobs.rs        progress of long file operations + the progress window
  undo.rs        the app-wide undo stack (Ctrl+Z)
  zipfs.rs       browsing and extracting zip files
  shell.rs       Explorer's right-click menu, admin retries, drives, network shares
  views/
    files.rs     file list
    preview.rs   preview (text, Markdown, pictures with zoom, folders)
    imaging.rs   picture decoding: image crate + Windows Imaging Component
    pdf.rs       PDF pages via Windows.Data.Pdf, rendered on demand
    terminal.rs  terminal + shell detection + OSC 7 cwd tracking
    search.rs    parallel name search
```

## Documentation site

The site at <https://haderlka.github.io/FileForge/> is the plain HTML page in `docs/` (screenshots in `docs/img/`). The **Pages** workflow (`.github/workflows/pages.yml`) publishes it on every push to `main` that changes `docs/`. One-time setup: **Settings → Pages → Source: GitHub Actions**.

## Known gaps / next steps

* Drag & drop to and from Explorer and other apps (copy and paste already works). Email attachments copied in Outlook and files copied inside Explorer's own zip view can't be pasted yet, because they are not files on disk.
* Undo has no redo yet. Zip files are read-only (no adding or deleting inside them), and zips inside zips open in the app Windows has for them.
* Terminal: no mouse text selection yet (Ctrl+V paste works; Ctrl+C sends interrupt).
* Real Windows shell icons and thumbnails (currently emoji icons).
* The persistent whole-disk index described above.

## License

[MIT](LICENSE)
