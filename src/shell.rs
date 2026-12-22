//! Windows shell integration:
//!
//! * the real Explorer right-click menu for files and folder backgrounds
//!   ([`context_menu`]), including "Open with", "Send to", Properties and
//!   whatever other programs added to it;
//! * retrying failed copies, moves and deletes through Windows' own file
//!   operation engine, which asks for administrator rights where needed
//!   ([`run_admin_op`]);
//! * drive types and labels, and the shared folders of a network computer.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};

/// What to retry with administrator rights.
#[derive(Clone, Debug)]
pub enum AdminOp {
    /// (source, full target path)
    Copy(Vec<(PathBuf, PathBuf)>),
    Move(Vec<(PathBuf, PathBuf)>),
    Recycle(Vec<PathBuf>),
}

impl AdminOp {
    pub fn len(&self) -> usize {
        match self {
            AdminOp::Copy(v) | AdminOp::Move(v) => v.len(),
            AdminOp::Recycle(v) => v.len(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Network,
    Optical,
    Other,
}

#[derive(Clone, Debug)]
pub struct Drive {
    pub root: PathBuf,
    pub kind: DriveKind,
    /// Volume label, or the share (`\\server\share`) of a mapped network drive.
    pub label: String,
}

impl Drive {
    pub fn icon(&self) -> &'static str {
        match self.kind {
            DriveKind::Network => "🌐",
            DriveKind::Removable => "🔌",
            DriveKind::Optical => "💿",
            _ => "💽",
        }
    }

    /// "C:  Windows" / "Z:  \\nas\media"
    pub fn title(&self) -> String {
        let letter = self.root.to_string_lossy().trim_end_matches('\\').to_string();
        if self.label.is_empty() {
            letter
        } else {
            format!("{letter}  {}", self.label)
        }
    }
}

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// Remembers the main window (menus and shell dialogs belong to it).
pub fn set_main_window(hwnd: isize) {
    MAIN_HWND.store(hwnd, Ordering::Relaxed);
}

pub(crate) fn main_window() -> isize {
    MAIN_HWND.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub use imp::{context_menu, drives, is_network, list_shares, run_admin_op};

#[cfg(windows)]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::NetworkManagement::NetManagement::NetApiBufferFree;
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, NetShareEnum, SHARE_INFO_1};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoUninitialize, IBindCtx,
    };
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::{HSTRING, Interface, PCSTR, PCWSTR, PSTR, PWSTR};

    struct Com(bool);
    impl Com {
        fn init() -> Com {
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            Com(hr.is_ok())
        }
    }
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// An absolute item ID list, freed on drop.
    struct Pidl(*mut ITEMIDLIST);
    impl Drop for Pidl {
        fn drop(&mut self) {
            unsafe { ILFree(Some(self.0)) };
        }
    }

    fn parse(p: &Path) -> windows::core::Result<Pidl> {
        let mut pidl = std::ptr::null_mut();
        let name = HSTRING::from(crate::fsutil::plain_path(p).as_os_str());
        unsafe { SHParseDisplayName(&name, None::<&IBindCtx>, &mut pidl, 0, None)? };
        Ok(Pidl(pidl))
    }

    thread_local! {
        /// The menu being shown, for the messages its submenus need.
        static CURRENT: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
    }

    /// Forwards the messages that draw and fill submenus ("Open with",
    /// "Send to", icons) to the shell while the menu is open.
    unsafe extern "system" fn subclass(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
        if matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
            let handled = CURRENT.with(|c| {
                let menu = c.borrow();
                let menu = menu.as_ref()?;
                if let Ok(m3) = menu.cast::<IContextMenu3>() {
                    let mut r = LRESULT(0);
                    if unsafe { m3.HandleMenuMsg2(msg, wp, lp, Some(&mut r)) }.is_ok() {
                        return Some(r);
                    }
                } else if let Ok(m2) = menu.cast::<IContextMenu2>()
                    && unsafe { m2.HandleMenuMsg(msg, wp, lp) }.is_ok()
                {
                    return Some(LRESULT(if msg == WM_INITMENUPOPUP { 0 } else { 1 }));
                }
                None
            });
            if let Some(r) = handled {
                return r;
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
    }

    /// Shows Explorer's right-click menu at the mouse pointer, for `items`
    /// (all in one folder) or, with `items` empty, for the background of
    /// `folder`. Blocks until the menu closes, like Explorer.
    ///
    /// Returns `Ok(Some(verb))` for "rename" and "delete": those are left to
    /// FileForge so they work in place and can be undone. Everything else
    /// is run by the shell.
    pub fn context_menu(folder: &Path, items: &[PathBuf], extended: bool) -> Result<Option<String>, String> {
        let hwnd = HWND(main_window() as *mut core::ffi::c_void);
        if hwnd.0.is_null() {
            return Err("the main window is not known yet".into());
        }
        let _com = Com::init();
        let err = |e: windows::core::Error| e.message().to_string();
        unsafe {
            let menu: IContextMenu = if items.is_empty() {
                let pidl = parse(folder).map_err(err)?;
                let desktop = SHGetDesktopFolder().map_err(err)?;
                let shell_folder: IShellFolder = if (*pidl.0).mkid.cb == 0 {
                    desktop
                } else {
                    desktop.BindToObject(pidl.0, None::<&IBindCtx>).map_err(err)?
                };
                shell_folder.CreateViewObject(hwnd).map_err(err)?
            } else {
                let pidls = items.iter().map(|p| parse(p)).collect::<Result<Vec<_>, _>>().map_err(err)?;
                let parent: IShellFolder = SHBindToParent(pidls[0].0, None).map_err(err)?;
                let children: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| ILFindLastID(p.0) as *const _).collect();
                parent.GetUIObjectOf(hwnd, &children, None).map_err(err)?
            };
            let hmenu = CreatePopupMenu().map_err(err)?;
            const FIRST: u32 = 1;
            const CMF_CANRENAME: u32 = 0x10;
            let mut flags = CMF_NORMAL | CMF_CANRENAME;
            if extended {
                flags |= CMF_EXTENDEDVERBS;
            }
            if let Err(e) = menu.QueryContextMenu(hmenu, 0, FIRST, 0x7FFF, flags).ok() {
                let _ = DestroyMenu(hmenu);
                return Err(err(e));
            }
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            CURRENT.with(|c| *c.borrow_mut() = Some(menu.clone()));
            let subclassed = SetWindowSubclass(hwnd, Some(subclass), 0xFF0F, 0).as_bool();
            let cmd = TrackPopupMenuEx(hmenu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, pt.x, pt.y, hwnd, None).0;
            if subclassed {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass), 0xFF0F);
            }
            CURRENT.with(|c| *c.borrow_mut() = None);
            let _ = DestroyMenu(hmenu);
            if cmd <= 0 {
                return Ok(None);
            }
            let id = cmd as u32 - FIRST;
            let mut buf = [0u16; 128];
            let verb = match menu.GetCommandString(id as usize, GCS_VERBW, None, PSTR(buf.as_mut_ptr().cast()), buf.len() as u32) {
                Ok(()) => {
                    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                    String::from_utf16_lossy(&buf[..len]).to_lowercase()
                }
                Err(_) => String::new(),
            };
            if !items.is_empty() && (verb == "rename" || verb == "delete") {
                return Ok(Some(verb));
            }
            let dir = HSTRING::from(crate::fsutil::plain_path(folder).as_os_str());
            const CMIC_MASK_UNICODE: u32 = 0x4000;
            let info = CMINVOKECOMMANDINFOEX {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE,
                hwnd,
                lpVerb: PCSTR(id as usize as *const u8),
                lpVerbW: PCWSTR(id as usize as *const u16),
                lpDirectoryW: PCWSTR(dir.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ptInvoke: pt,
                ..Default::default()
            };
            menu.InvokeCommand(&info as *const CMINVOKECOMMANDINFOEX as *const CMINVOKECOMMANDINFO)
                .map_err(err)?;
            Ok(None)
        }
    }

    /// Runs `op` through IFileOperation on a worker thread. Windows shows its
    /// own progress, asks for administrator rights where needed and puts
    /// deleted items in the Recycle Bin.
    pub fn run_admin_op(op: AdminOp) {
        std::thread::spawn(move || {
            let n = op.len();
            let res = (|| -> windows::core::Result<bool> {
                let _com = Com::init();
                unsafe {
                    let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
                    let hwnd = HWND(main_window() as *mut core::ffi::c_void);
                    if !hwnd.0.is_null() {
                        fo.SetOwnerWindow(hwnd)?;
                    }
                    // Deletes keep Windows' own questions, so an item too big for the
                    // Recycle Bin is never deleted for good without asking.
                    let flags = if matches!(op, AdminOp::Recycle(_)) {
                        FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE
                    } else {
                        FOF_NOCONFIRMATION | FOF_NOCONFIRMMKDIR | FOF_ALLOWUNDO
                    };
                    fo.SetOperationFlags(flags)?;
                    let item = |p: &Path| -> windows::core::Result<IShellItem> {
                        SHCreateItemFromParsingName(&HSTRING::from(crate::fsutil::plain_path(p).as_os_str()), None::<&IBindCtx>)
                    };
                    match &op {
                        AdminOp::Copy(pairs) | AdminOp::Move(pairs) => {
                            for (src, target) in pairs {
                                let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
                                    continue;
                                };
                                let (src, dir, name) = (item(src)?, item(dir)?, HSTRING::from(name));
                                if matches!(op, AdminOp::Copy(_)) {
                                    fo.CopyItem(&src, &dir, &name, None::<&IFileOperationProgressSink>)?;
                                } else {
                                    fo.MoveItem(&src, &dir, &name, None::<&IFileOperationProgressSink>)?;
                                }
                            }
                        }
                        AdminOp::Recycle(paths) => {
                            for p in paths {
                                fo.DeleteItem(&item(p)?, None::<&IFileOperationProgressSink>)?;
                            }
                        }
                    }
                    fo.PerformOperations()?;
                    Ok(fo.GetAnyOperationsAborted()?.as_bool())
                }
            })();
            let verb = match op {
                AdminOp::Copy(_) => "Copied",
                AdminOp::Move(_) => "Moved",
                AdminOp::Recycle(_) => "Moved to the Recycle Bin:",
            };
            crate::fsutil::report(match res {
                Ok(false) => format!("{verb} {n} item(s) with administrator rights (Explorer's Undo can reverse it)"),
                Ok(true) => "The operation was cancelled or not allowed".into(),
                Err(e) => format!("Windows could not do it: {}", e.message()),
            });
            crate::jobs::repaint();
        });
    }

    /// On a network share (a `\\server\share` path or a mapped network drive),
    /// which has no Recycle Bin.
    pub fn is_network(p: &Path) -> bool {
        use std::path::{Component, Prefix};
        match p.components().next() {
            Some(Component::Prefix(px)) => match px.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                    let root = HSTRING::from(format!("{}:\\", d as char));
                    unsafe { GetDriveTypeW(&root) == 4 }
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn wide_str(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// Drive letters with type and label. Mapped network drives are listed
    /// even when their server is offline; nothing here waits for the network.
    pub fn drives() -> Vec<Drive> {
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for i in 0..26u32 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = format!("{letter}:\\");
            let hroot = HSTRING::from(root.as_str());
            let kind = match unsafe { GetDriveTypeW(&hroot) } {
                2 => DriveKind::Removable,
                3 => DriveKind::Fixed,
                4 => DriveKind::Network,
                5 => DriveKind::Optical,
                _ => DriveKind::Other,
            };
            let label = match kind {
                DriveKind::Network => {
                    let mut buf = [0u16; 512];
                    let mut len = buf.len() as u32;
                    let local = HSTRING::from(format!("{letter}:"));
                    let r = unsafe { WNetGetConnectionW(&local, Some(PWSTR(buf.as_mut_ptr())), &mut len) };
                    if r.0 == 0 { wide_str(&buf) } else { String::new() }
                }
                DriveKind::Removable | DriveKind::Optical if std::fs::metadata(&root).is_err() => continue, // no media
                _ => {
                    let mut buf = [0u16; 261];
                    match unsafe { GetVolumeInformationW(&hroot, Some(&mut buf), None, None, None, None) } {
                        Ok(()) => wide_str(&buf),
                        Err(_) => String::new(),
                    }
                }
            };
            out.push(Drive {
                root: PathBuf::from(root),
                kind,
                label,
            });
        }
        out
    }

    /// The shared folders of a network computer (`server` without
    /// backslashes): (name, hidden) where hidden are admin shares like C$.
    pub fn list_shares(server: &str) -> std::io::Result<Vec<(String, bool)>> {
        let name = HSTRING::from(format!("\\\\{server}"));
        let mut buf: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let r = unsafe { NetShareEnum(&name, 1, &mut buf, u32::MAX, &mut read, &mut total, None) };
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r as i32));
        }
        let mut out = Vec::new();
        if !buf.is_null() {
            let infos = unsafe { std::slice::from_raw_parts(buf as *const SHARE_INFO_1, read as usize) };
            for info in infos {
                const STYPE_SPECIAL: u32 = 0x8000_0000;
                let ty = info.shi1_type.0;
                if ty & 0xFF != 0 {
                    continue; // printers, IPC
                }
                let share = unsafe { info.shi1_netname.to_string() }.unwrap_or_default();
                out.push((share.clone(), ty & STYPE_SPECIAL != 0 || share.ends_with('$')));
            }
            unsafe { NetApiBufferFree(Some(buf as *const core::ffi::c_void)) };
        }
        Ok(out)
    }
}

#[cfg(not(windows))]
pub fn context_menu(_folder: &Path, _items: &[PathBuf], _extended: bool) -> Result<Option<String>, String> {
    Err("the system menu is only available on Windows".into())
}

#[cfg(not(windows))]
pub fn run_admin_op(_op: AdminOp) {
    crate::fsutil::report("Administrator retries are only available on Windows".into());
}

#[cfg(not(windows))]
pub fn is_network(_p: &Path) -> bool {
    false
}

#[cfg(not(windows))]
pub fn drives() -> Vec<Drive> {
    vec![Drive {
        root: PathBuf::from("/"),
        kind: DriveKind::Fixed,
        label: String::new(),
    }]
}

#[cfg(not(windows))]
pub fn list_shares(_server: &str) -> std::io::Result<Vec<(String, bool)>> {
    Err(std::io::Error::other("network shares are only listed on Windows"))
}
