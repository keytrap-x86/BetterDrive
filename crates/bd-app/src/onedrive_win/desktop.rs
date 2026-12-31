//! Preserve the Explorer desktop view across Known Folder moves and in-place
//! provider changes. The view and its PIDLs never leave their COM apartment.
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Com::{CoCreateInstance, IServiceProvider, CLSCTX_LOCAL_SERVER};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IFolderView2, IShellBrowser, IShellWindows, SHGetNameFromIDList, SID_STopLevelBrowser, ShellWindows, CSIDL_DESKTOP,
    FWF_AUTOARRANGE, SIGDN_DESKTOPABSOLUTEPARSING, SVGIO_ALLVIEW, SVSI_NOTAKEFOCUS, SVSI_POSITIONITEM, SWC_DESKTOP,
    SWFO_NEEDDISPATCH,
};

use super::{known_folder_path_api, profile::Apartment, relative_inside, same_path, CoTaskMemGuard, FOLDERID_Desktop};
use crate::desktop_icons::{icon_key, Layout};

// Defined as a macro in ShObjIdl.h, absent from the generated _SVSIF enum.
const SVSI_NOSTATECHANGE: u32 = 0x8000_0000;

struct Desktop {
    view: IFolderView2,
    ids: Vec<CoTaskMemGuard>,
    layout: Layout,
}

impl Desktop {
    fn read(path: &Path) -> windows::core::Result<Option<Self>> {
        // SAFETY: the calling thread holds an apartment throughout. Each out
        // parameter is live for the call and all interfaces stay on this thread.
        let view: IFolderView2 = unsafe {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
            let mut hwnd = 0;
            let dispatch = windows.FindWindowSW(
                &VARIANT::from(CSIDL_DESKTOP as i32),
                &VARIANT::default(),
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )?;
            let browser: IShellBrowser = dispatch
                .cast::<IServiceProvider>()?
                .QueryService(&SID_STopLevelBrowser)?;
            browser.QueryActiveShellView()?.cast()?
        };
        // SAFETY: these are read-only queries on the live desktop view.
        let count = unsafe {
            if view.GetCurrentFolderFlags()? & FWF_AUTOARRANGE.0 as u32 != 0 {
                return Ok(None);
            }
            view.ItemCount(SVGIO_ALLVIEW)?
        };
        let mut ids = Vec::new();
        let mut positions = Vec::new();
        for index in 0..count {
            // SAFETY: Item allocates a child ID relative to the shell namespace
            // root (Desktop). Both COM allocations are owned until their last
            // use, including on skipped entries during a concurrent refresh.
            unsafe {
                let Ok(id) = view.Item(index) else { continue };
                if id.is_null() {
                    continue;
                }
                let guard = CoTaskMemGuard(id.cast());
                let Ok(point) = view.GetItemPosition(id) else { continue };
                let Ok(name) = SHGetNameFromIDList(id, SIGDN_DESKTOPABSOLUTEPARSING) else {
                    continue;
                };
                let _name = CoTaskMemGuard(name.0);
                if name.is_null() {
                    continue;
                }
                let Ok(name) = name.to_string() else { continue };
                if !name.is_empty() {
                    positions.push((icon_key(path, &name), point.x, point.y));
                    ids.push(guard);
                }
            }
        }
        Ok(Some(Self {
            view,
            ids,
            layout: Layout(positions),
        }))
    }

    fn apply(&self, saved: &Layout) -> windows::core::Result<(usize, usize)> {
        let (matched, moves) = saved.corrections(&self.layout);
        if !moves.is_empty() {
            let (ids, points): (Vec<_>, Vec<_>) = moves
                .iter()
                .map(|&(i, x, y)| (self.ids[i].0.cast_const().cast(), POINT { x, y }))
                .unzip();
            // SAFETY: both arrays have the same length and every ID is still
            // owned by this exact view snapshot. Do not select or focus icons.
            unsafe {
                self.view.SelectAndPositionItems(
                    ids.len() as u32,
                    ids.as_ptr(),
                    Some(points.as_ptr()),
                    SVSI_POSITIONITEM.0 as u32 | SVSI_NOTAKEFOCUS.0 as u32 | SVSI_NOSTATECHANGE,
                )?;
            }
        }
        Ok((matched, moves.len()))
    }
}

fn is_desktop(path: &Path) -> bool {
    known_folder_path_api(&FOLDERID_Desktop).is_some_and(|p| same_path(&p, path))
}

pub(crate) fn capture_in(root: &Path) -> Option<(PathBuf, Layout)> {
    let path = known_folder_path_api(&FOLDERID_Desktop)?;
    relative_inside(&path, root)?;
    let layout = capture(&path)?;
    Some((path, layout))
}

pub(crate) fn capture(source: &Path) -> Option<Layout> {
    let _apartment = Apartment::enter().ok()?;
    if !is_desktop(source) {
        return None;
    }
    match Desktop::read(source) {
        Ok(Some(desktop)) if !desktop.layout.0.is_empty() => {
            tracing::info!(target: "bd::migration", icons = desktop.ids.len(), "saved Desktop positions");
            Some(desktop.layout)
        }
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(target: "bd::migration", %error, "could not read Desktop positions");
            None
        }
    }
}

pub(crate) fn restore(target: &Path, layout: Layout) {
    let target = target.to_owned();
    // Shell notifications and placeholder creation are asynchronous. Reopen
    // the view on each pass and give even an unchanged first view a chance
    // to refresh. Never hold the migration journal while waiting for Explorer.
    let worker = std::thread::Builder::new().name("bd-desktop".into()).spawn(move || {
        let Ok(_apartment) = Apartment::enter() else {
            tracing::warn!(target: "bd::migration", "could not connect to Explorer to restore Desktop positions");
            return;
        };
        let total = layout.0.len();
        let delays = [250, 750, 2000, 3000, 5000];
        for (pass, delay) in delays.into_iter().enumerate() {
            let last = pass + 1 == delays.len();
            std::thread::sleep(Duration::from_millis(delay));
            if !is_desktop(&target) {
                return;
            }
            let result = Desktop::read(&target).and_then(|desktop| {
                desktop
                    .filter(|_| is_desktop(&target))
                    .map(|d| d.apply(&layout))
                    .transpose()
            });
            match result {
                Ok(None) => return,
                Ok(Some((matched, moved))) => {
                    tracing::debug!(target: "bd::migration", matched, moved, "checked Desktop positions");
                    if pass >= 2 && moved == 0 && matched == total {
                        tracing::info!(target: "bd::migration", matched, "verified Desktop positions");
                        return;
                    }
                    if last && matched < total {
                        tracing::warn!(target: "bd::migration", matched, total, "some Desktop icons could not be matched");
                    }
                }
                Err(error) if last => tracing::warn!(target: "bd::migration", %error, "could not restore Desktop positions"),
                Err(error) => tracing::debug!(target: "bd::migration", %error, "Desktop view unavailable"),
            }
        }
    });
    if let Err(error) = worker {
        tracing::warn!(target: "bd::migration", %error, "could not restore Desktop positions");
    }
}
