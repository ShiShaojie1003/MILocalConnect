//! Dragging the files already staged on the floating island out to another app.
//!
//! The island's drag-in gesture is handled by the GPUI view, but dragging files
//! *out* has to use OLE so Explorer, chat apps and other drop targets see the
//! normal files from the draft. OLE enters a modal message loop, so it runs on
//! a dedicated STA thread instead of inside a GPUI event callback. The GPUI
//! poller watches the atomics below and dismisses the island after a successful
//! drop.

use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_NOTIMPL,
    E_OUTOFMEMORY, GlobalFree, HGLOBAL, POINT, S_OK,
};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, IDataObject_Impl, STGMEDIUM, STGMEDIUM_0,
    TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
    IDropSource_Impl, OleInitialize, OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::DROPFILES;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::{BOOL, HRESULT, Result, implement};

/// One drag-out at a time. Used to reject repeated mouse-down events while the
/// OLE loop is still running.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Set by the OLE thread only when the target accepted the copy. Consumed by
/// `tick_shelf`, which then clears and hides the island.
static COMPLETED: AtomicBool = AtomicBool::new(false);

/// Whether a shelf-to-desktop OLE drag is currently in progress.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Takes a successful drag-out completion once. Cancelled drags leave the
/// staged draft alone.
pub(crate) fn take_completed() -> bool {
    COMPLETED.swap(false, Ordering::SeqCst)
}

/// Drops any pending completion notification (used when explicitly clearing
/// or resetting the draft).
pub(crate) fn reset() {
    COMPLETED.store(false, Ordering::SeqCst);
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn is_hdrop(format: &FORMATETC) -> bool {
    format.cfFormat == CF_HDROP.0
        && format.dwAspect == DVASPECT_CONTENT.0
        && format.lindex == -1
        && format.tymed & TYMED_HGLOBAL.0 as u32 != 0
}

/// The OLE data object that exposes the staged files as a regular CF_HDROP
/// clipboard format. It deliberately supports copy only.
#[implement(IDataObject)]
struct StagedFilesDataObject {
    paths: Vec<PathBuf>,
}

impl IDataObject_Impl for StagedFilesDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> Result<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(DV_E_FORMATETC.into());
        }
        let format = unsafe { &*pformatetcin };
        if !is_hdrop(format) {
            return Err(DV_E_FORMATETC.into());
        }

        use std::os::windows::ffi::OsStrExt;
        let mut wide = Vec::<u16>::new();
        for path in &self.paths {
            wide.extend(path.as_os_str().encode_wide());
            wide.push(0);
        }
        wide.push(0);

        let header_size = std::mem::size_of::<DROPFILES>();
        let byte_len = header_size + wide.len() * std::mem::size_of::<u16>();
        let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, byte_len) }
            .map_err(|_| E_OUTOFMEMORY)?;
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(E_OUTOFMEMORY.into());
        }
        unsafe {
            ptr.cast::<DROPFILES>().write(DROPFILES {
                pFiles: header_size as u32,
                pt: POINT::default(),
                fNC: BOOL(0),
                fWide: BOOL(1),
            });
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                ptr.add(header_size).cast::<u16>(),
                wide.len(),
            );
            let _ = GlobalUnlock(hglobal);
        }
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hglobal },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _pformatetc: *const FORMATETC, _pmedium: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if !pformatetc.is_null() && is_hdrop(unsafe { &*pformatetc }) {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        _pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(
        &self,
        _dwdirection: u32,
    ) -> Result<windows::Win32::System::Com::IEnumFORMATETC> {
        Err(E_NOTIMPL.into())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: windows::core::Ref<windows::Win32::System::Com::IAdviseSink>,
    ) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumDAdvise(&self) -> Result<windows::Win32::System::Com::IEnumSTATDATA> {
        Err(E_NOTIMPL.into())
    }
}

/// OLE asks this object whether the drag should continue, drop, or cancel.
#[implement(IDropSource)]
struct ShelfFilesDropSource;

impl IDropSource_Impl for ShelfFilesDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if grfkeystate.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

struct OleGuard;

impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn run_drag(paths: Vec<PathBuf>) {
    // SAFETY: this dedicated thread owns its OLE apartment for the duration of
    // the guard and no GPUI borrow can be active on it.
    if unsafe { OleInitialize(None) }.is_err() {
        ACTIVE.store(false, Ordering::SeqCst);
        return;
    }
    let _ole = OleGuard;
    // OLE samples the mouse through the calling thread's input queue. A fresh
    // worker has no queue of its own, so attach it to the foreground input
    // while the drag is live. Otherwise DoDragDrop cannot observe the release
    // and stays blocked after the gesture ends.
    let foreground = unsafe { GetForegroundWindow() };
    let foreground_thread = if foreground.0.is_null() {
        0
    } else {
        unsafe { GetWindowThreadProcessId(foreground, None) }
    };
    let worker_thread = unsafe { GetCurrentThreadId() };
    let attached = foreground_thread != 0
        && foreground_thread != worker_thread
        && unsafe { AttachThreadInput(worker_thread, foreground_thread, true) }.as_bool();
    let data: IDataObject = StagedFilesDataObject { paths }.into();
    let source: IDropSource = ShelfFilesDropSource.into();
    let mut effect = DROPEFFECT_NONE;
    let _ = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    if attached {
        let _ = unsafe { AttachThreadInput(worker_thread, foreground_thread, false) };
    }
    if effect.0 & DROPEFFECT_COPY.0 != 0 {
        COMPLETED.store(true, Ordering::SeqCst);
    }
    ACTIVE.store(false, Ordering::SeqCst);
}

/// Starts an OLE copy drag for `paths`. Returns immediately.
pub(crate) fn begin(paths: Vec<PathBuf>) -> bool {
    if paths.is_empty() || ACTIVE.swap(true, Ordering::AcqRel) {
        return false;
    }
    let spawned = std::thread::Builder::new()
        .name("mcl-shelf-drag-out".to_owned())
        .spawn(move || run_drag(paths));
    if spawned.is_err() {
        ACTIVE.store(false, Ordering::SeqCst);
        return false;
    }
    true
}
