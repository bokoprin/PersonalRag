#![cfg_attr(windows, windows_subsystem = "windows")]

use personalrag_v2::extraction::ExtractorConfig;
use std::path::PathBuf;

#[derive(Clone, Debug)]
struct GuiArgs {
    root: PathBuf,
    store: PathBuf,
    extractor: ExtractorConfig,
}

fn parse_args() -> Result<GuiArgs, String> {
    let mut root = std::env::var_os("PERSONALRAG_ROOT").map(PathBuf::from);
    let mut store = std::env::var_os("PERSONALRAG_STORE").map(PathBuf::from);
    let mut extractor = ExtractorConfig::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--root" => {
                root = Some(PathBuf::from(args.next().ok_or("--root requires a path")?));
            }
            "--store" => {
                store = Some(PathBuf::from(args.next().ok_or("--store requires a path")?));
            }
            "--pdftotext" => {
                extractor.pdftotext =
                    PathBuf::from(args.next().ok_or("--pdftotext requires a path")?);
            }
            "--unzip" => {
                extractor.unzip = PathBuf::from(args.next().ok_or("--unzip requires a path")?);
            }
            "--zstd" => {
                extractor.zstd = PathBuf::from(args.next().ok_or("--zstd requires a path")?);
            }
            "--help" | "-h" => return Err(usage()),
            other => return Err(format!("unknown argument: {other}\n\n{}", usage())),
        }
    }
    let root = root.unwrap_or_else(|| PathBuf::from(r"C:\"));
    let store = store.or_else(|| default_store(&root)).ok_or_else(usage)?;
    Ok(GuiArgs {
        root,
        store,
        extractor,
    })
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Keep the index out of the user's document tree: %LOCALAPPDATA%\PersonalRag\store.
fn default_store(root: &std::path::Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let default_root = std::path::Path::new(r"C:\");
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".local/share")))
        .map(|base| {
            let store = base.join("PersonalRag").join("store");
            if root == default_root {
                return store;
            }
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            root.hash(&mut hasher);
            store.join(format!("root-{:016x}", hasher.finish()))
        })
}

fn usage() -> String {
    concat!(
        "PersonalRag V2 GUI\n",
        "Usage: personalrag-v2-gui --root <indexed-root> --store <index-store> ",
        "[--pdftotext <path>] [--unzip <path>] [--zstd <path>]\n",
        "PERSONALRAG_ROOT and PERSONALRAG_STORE may be used instead of --root/--store.\n",
        "Without --root, search C: and folders added in PersonalRag.\n",
        "With --root, use the PersonalRag index in --store (default: %LOCALAPPDATA%\\PersonalRag\\store)."
    )
    .to_string()
}

#[cfg(not(windows))]
fn main() {
    match parse_args() {
        Ok(args) => {
            eprintln!(
                "PersonalRag V2 GUI is Windows-only. Parsed root={} store={} pdftotext={} unzip={} zstd={}",
                args.root.display(),
                args.store.display(),
                args.extractor.pdftotext.display(),
                args.extractor.unzip.display(),
                args.extractor.zstd.display()
            );
        }
        Err(error) => eprintln!("{error}"),
    }
}

#[cfg(windows)]
fn main() {
    let result = parse_args().and_then(windows_ui::run);
    if let Err(error) = result {
        windows_ui::show_error("PersonalRag V2", &error);
    }
}

#[cfg(windows)]
#[path = "personalrag_gui/scan.rs"]
mod scan;

#[cfg(windows)]
mod windows_ui {
    use super::{GuiArgs, scan};
    use personalrag_v2::content_index::ContentIndex;
    use personalrag_v2::extraction::ExtractorConfig;
    use personalrag_v2::gui::{
        GuiContentMode, GuiFileScope, GuiResultRow, GuiSearchRequest, GuiSearchResponse,
        format_file_size, format_modified_ns_utc,
    };
    use std::ffi::c_void;
    use std::mem;
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::thread;
    use std::time::Duration;

    type Bool = i32;
    type Uint = u32;
    type Dword = u32;
    type Wparam = usize;
    type Lparam = isize;
    type Lresult = isize;
    type Hwnd = *mut c_void;
    type Hinstance = *mut c_void;
    type Hicon = *mut c_void;
    type Hcursor = *mut c_void;
    type Hbrush = *mut c_void;
    type Hmenu = *mut c_void;
    type Hfont = *mut c_void;

    const TRUE: Bool = 1;
    const CW_USEDEFAULT: i32 = 0x8000_0000_u32 as i32;
    const SW_SHOW: i32 = 5;
    const COLOR_WINDOW: isize = 5;
    const IDC_ARROW: usize = 32512;
    const DEFAULT_GUI_FONT: i32 = 17;
    const GWLP_USERDATA: i32 = -21;

    const WS_OVERLAPPEDWINDOW: Dword = 0x00cf_0000;
    const WS_CHILD: Dword = 0x4000_0000;
    const WS_VISIBLE: Dword = 0x1000_0000;
    const WS_TABSTOP: Dword = 0x0001_0000;
    const WS_BORDER: Dword = 0x0080_0000;
    const WS_VSCROLL: Dword = 0x0020_0000;
    const ES_AUTOHSCROLL: Dword = 0x0080;
    const ES_MULTILINE: Dword = 0x0004;
    const ES_AUTOVSCROLL: Dword = 0x0040;
    const ES_READONLY: Dword = 0x0800;
    const BS_PUSHBUTTON: Dword = 0;
    const BS_AUTOCHECKBOX: Dword = 0x0003;
    const CBS_DROPDOWNLIST: Dword = 0x0003;
    const LVS_REPORT: Dword = 0x0001;
    const LVS_SINGLESEL: Dword = 0x0004;
    const LVS_SHOWSELALWAYS: Dword = 0x0008;
    const LVS_EX_GRIDLINES: Wparam = 0x0000_0001;
    const LVS_EX_FULLROWSELECT: Wparam = 0x0000_0020;
    const LVS_EX_DOUBLEBUFFER: Wparam = 0x0001_0000;

    const WM_CREATE: Uint = 0x0001;
    const WM_DESTROY: Uint = 0x0002;
    const WM_SIZE: Uint = 0x0005;
    const WM_SETFOCUS: Uint = 0x0007;
    const WM_COMMAND: Uint = 0x0111;
    const WM_KEYDOWN: Uint = 0x0100;
    const VK_F5: usize = 0x74;
    const WM_TIMER: Uint = 0x0113;
    const WM_NOTIFY: Uint = 0x004e;
    const WM_NCDESTROY: Uint = 0x0082;
    const WM_SETFONT: Uint = 0x0030;
    const WM_APP_CONTENT_STATUS: Uint = 0x8004;
    const WM_APP_CONTENT_SEARCH: Uint = 0x8005;

    const EN_CHANGE: u16 = 0x0300;
    const BN_CLICKED: u16 = 0;
    const CBN_SELCHANGE: u16 = 1;
    const BM_GETCHECK: Uint = 0x00f0;
    const BST_CHECKED: Lresult = 1;
    const CB_ADDSTRING: Uint = 0x0143;
    const CB_GETCURSEL: Uint = 0x0147;
    const CB_SETCURSEL: Uint = 0x014e;

    const LVM_FIRST: Uint = 0x1000;
    const LVM_DELETEALLITEMS: Uint = LVM_FIRST + 9;
    const LVM_GETNEXTITEM: Uint = LVM_FIRST + 12;
    const LVM_SETCOLUMNWIDTH: Uint = LVM_FIRST + 30;
    const LVM_SETEXTENDEDLISTVIEWSTYLE: Uint = LVM_FIRST + 54;
    const LVM_SETITEMW: Uint = LVM_FIRST + 76;
    const LVM_INSERTITEMW: Uint = LVM_FIRST + 77;
    const LVM_INSERTCOLUMNW: Uint = LVM_FIRST + 97;
    const LVNI_SELECTED: Lparam = 0x0002;
    const LVIF_TEXT: Uint = 0x0001;
    const LVCF_FMT: Uint = 0x0001;
    const LVCF_WIDTH: Uint = 0x0002;
    const LVCF_TEXT: Uint = 0x0004;
    const LVCF_SUBITEM: Uint = 0x0008;
    const LVCFMT_LEFT: i32 = 0;
    const LVIS_SELECTED: Uint = 0x0002;

    const NM_DBLCLK: i32 = -3;
    const NM_RETURN: i32 = -4;
    const LVN_ITEMCHANGED: i32 = -101;

    const ICC_LISTVIEW_CLASSES: Dword = 0x0000_0001;

    const ID_FILE_EDIT: usize = 1001;
    const ID_CONTENT_EDIT: usize = 1002;
    const ID_PATH_CHECK: usize = 1003;
    const ID_CASE_CHECK: usize = 1004;
    const ID_MODE_COMBO: usize = 1005;
    const ID_RESULTS: usize = 1006;
    const ID_PREVIEW: usize = 1007;
    const ID_STATUS: usize = 1008;
    const ID_OPEN: usize = 1009;
    const ID_REVEAL: usize = 1010;
    const ID_RELOAD: usize = 1011;
    const ID_MORE: usize = 1014;
    const ID_ADD_FOLDER: usize = 1015;
    const ID_REMOVE_FOLDER: usize = 1017;
    const ID_WHOLE_WORD: usize = 1016;
    const ID_FILENAME_REGEX: usize = 1018;
    const SEARCH_TIMER: usize = 1;
    const SEARCH_DEBOUNCE_MS: Uint = 10;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: Uint,
        w_param: Wparam,
        l_param: Lparam,
        time: Dword,
        pt: Point,
        l_private: Dword,
    }

    #[repr(C)]
    struct WndClassExW {
        cb_size: Uint,
        style: Uint,
        wnd_proc: Option<unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        instance: Hinstance,
        icon: Hicon,
        cursor: Hcursor,
        background: Hbrush,
        menu_name: *const u16,
        class_name: *const u16,
        icon_sm: Hicon,
    }

    #[repr(C)]
    struct CreateStructW {
        create_params: *mut c_void,
        instance: Hinstance,
        menu: Hmenu,
        parent: Hwnd,
        cy: i32,
        cx: i32,
        y: i32,
        x: i32,
        style: i32,
        name: *const u16,
        class: *const u16,
        ex_style: Dword,
    }

    #[repr(C)]
    struct InitCommonControlsEx {
        size: Dword,
        icc: Dword,
    }

    #[repr(C)]
    struct NmHdr {
        hwnd_from: Hwnd,
        id_from: usize,
        code: Uint,
    }

    #[repr(C)]
    struct NmListView {
        hdr: NmHdr,
        item: i32,
        sub_item: i32,
        new_state: Uint,
        old_state: Uint,
        changed: Uint,
        action: Point,
        l_param: Lparam,
    }

    #[repr(C)]
    struct LvItemW {
        mask: Uint,
        item: i32,
        sub_item: i32,
        state: Uint,
        state_mask: Uint,
        text: *mut u16,
        text_max: i32,
        image: i32,
        l_param: Lparam,
        indent: i32,
        group_id: i32,
        columns: Uint,
        columns_ptr: *mut Uint,
        column_formats: *mut i32,
        group: i32,
    }

    #[repr(C)]
    struct LvColumnW {
        mask: Uint,
        fmt: i32,
        cx: i32,
        text: *mut u16,
        text_max: i32,
        sub_item: i32,
        image: i32,
        order: i32,
        min_width: i32,
        default_width: i32,
        ideal_width: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(class: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: Dword,
            class_name: *const u16,
            window_name: *const u16,
            style: Dword,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: Hwnd,
            menu: Hmenu,
            instance: Hinstance,
            param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn ShowWindow(hwnd: Hwnd, command: i32) -> Bool;
        fn UpdateWindow(hwnd: Hwnd) -> Bool;
        fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: Uint, max: Uint) -> Bool;
        fn TranslateMessage(msg: *const Msg) -> Bool;
        fn DispatchMessageW(msg: *const Msg) -> Lresult;
        fn PostQuitMessage(code: i32);
        fn LoadCursorW(instance: Hinstance, name: *const u16) -> Hcursor;
        fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: Lparam) -> Lparam;
        fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> Lparam;
        fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> Bool;
        fn MoveWindow(hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32, repaint: Bool) -> Bool;
        fn SetWindowTextW(hwnd: Hwnd, text: *const u16) -> Bool;
        fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, text: *mut u16, max: i32) -> i32;
        fn SendMessageW(hwnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn SetTimer(hwnd: Hwnd, id: usize, elapsed_ms: Uint, callback: *mut c_void) -> usize;
        fn KillTimer(hwnd: Hwnd, id: usize) -> Bool;
        fn SetFocus(hwnd: Hwnd) -> Hwnd;
        fn PostMessageW(hwnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Bool;
        fn MessageBoxW(hwnd: Hwnd, text: *const u16, caption: *const u16, kind: Uint) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> Hinstance;
    }

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetStockObject(object: i32) -> *mut c_void;
    }

    #[link(name = "comctl32")]
    unsafe extern "system" {
        fn InitCommonControlsEx(config: *const InitCommonControlsEx) -> Bool;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHBrowseForFolderW(info: *mut BrowseInfo) -> *mut c_void;
        fn SHGetPathFromIDListEx(
            item: *const c_void,
            path: *mut u16,
            size: u32,
            flags: u32,
        ) -> Bool;
        fn ShellExecuteW(
            hwnd: Hwnd,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> *mut c_void;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, mode: u32) -> i32;
        fn CoUninitialize();
        fn CoTaskMemFree(ptr: *mut c_void);
    }

    #[repr(C)]
    struct BrowseInfo {
        owner: Hwnd,
        root: *const c_void,
        display_name: *mut u16,
        title: *const u16,
        flags: u32,
        callback: *const c_void,
        parameter: isize,
        image: i32,
    }

    enum WorkerResponse {
        ContentStatus(String, bool),
        ContentSearch(u64, Result<(GuiSearchResponse, bool), String>),
    }

    struct AppState {
        file_label: Hwnd,
        content_label: Hwnd,
        file_edit: Hwnd,
        content_edit: Hwnd,
        path_check: Hwnd,
        case_check: Hwnd,
        mode_combo: Hwnd,
        results: Hwnd,
        preview: Hwnd,
        status: Hwnd,
        open_button: Hwnd,
        reveal_button: Hwnd,
        reload_button: Hwnd,
        more_button: Hwnd,
        add_folder: Hwnd,
        remove_folder: Hwnd,
        whole_word: Hwnd,
        filename_regex: Hwnd,
        more_results: bool,
        content_status: Hwnd,
        content_worker: DesktopContent,
        showing_content: bool,
        root: PathBuf,
        store: PathBuf,
        next_request: u64,
        latest_request: u64,
        max_files: usize,
        rows: Vec<GuiResultRow>,
    }

    pub fn run(args: GuiArgs) -> Result<(), String> {
        let launch = Box::new(Some(args));

        unsafe {
            let common = InitCommonControlsEx {
                size: mem::size_of::<InitCommonControlsEx>() as Dword,
                icc: ICC_LISTVIEW_CLASSES,
            };
            if InitCommonControlsEx(&common) == 0 {
                return Err("InitCommonControlsEx failed".to_string());
            }
            let instance = GetModuleHandleW(null());
            if instance.is_null() {
                return Err(last_error("GetModuleHandleW"));
            }
            let class_name = wide("PersonalRagV2GuiWindow");
            let title = wide("PersonalRag — Files and content");
            let class = WndClassExW {
                cb_size: mem::size_of::<WndClassExW>() as Uint,
                style: 0,
                wnd_proc: Some(window_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                instance,
                icon: null_mut(),
                cursor: LoadCursorW(null_mut(), IDC_ARROW as *const u16),
                background: (COLOR_WINDOW + 1) as Hbrush,
                menu_name: null(),
                class_name: class_name.as_ptr(),
                icon_sm: null_mut(),
            };
            if RegisterClassExW(&class) == 0 {
                return Err(last_error("RegisterClassExW"));
            }
            let launch_ptr = Box::into_raw(launch);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                1180,
                760,
                null_mut(),
                null_mut(),
                instance,
                launch_ptr.cast(),
            );
            if hwnd.is_null() {
                drop(Box::from_raw(launch_ptr));
                return Err(last_error("CreateWindowExW"));
            }
            drop(Box::from_raw(launch_ptr));
            ShowWindow(hwnd, SW_SHOW);
            UpdateWindow(hwnd);
            let mut msg: Msg = mem::zeroed();
            loop {
                let result = GetMessageW(&mut msg, null_mut(), 0, 0);
                if result == -1 {
                    return Err(last_error("GetMessageW"));
                }
                if result == 0 {
                    break;
                }
                if msg.message == WM_KEYDOWN && msg.w_param == VK_F5 {
                    SendMessageW(hwnd, WM_COMMAND, ID_RELOAD, 0);
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }

    pub fn show_error(caption: &str, error: &str) {
        unsafe {
            let caption = wide(caption);
            let error = wide(error);
            MessageBoxW(null_mut(), error.as_ptr(), caption.as_ptr(), 0x10);
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: Hwnd,
        msg: Uint,
        w_param: Wparam,
        l_param: Lparam,
    ) -> Lresult {
        match msg {
            WM_CREATE => {
                let create = unsafe { &*(l_param as *const CreateStructW) };
                let launch = unsafe { &mut *create.create_params.cast::<Option<GuiArgs>>() };
                let Some(args) = launch.take() else { return -1 };
                match unsafe { initialize_window(hwnd, args) } {
                    Ok(state) => {
                        let state = Box::into_raw(Box::new(state));
                        unsafe {
                            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as Lparam);
                            layout(hwnd, &*state);
                            SetFocus((*state).file_edit);
                            schedule_search(hwnd);
                        }
                        0
                    }
                    Err(error) => {
                        show_error("PersonalRag V2", &error);
                        -1
                    }
                }
            }
            WM_SIZE => {
                if let Some(state) = unsafe { state(hwnd) } {
                    unsafe { layout(hwnd, state) };
                }
                0
            }
            WM_SETFOCUS => {
                if let Some(state) = unsafe { state(hwnd) } {
                    unsafe { SetFocus(state.file_edit) };
                }
                0
            }
            WM_COMMAND => {
                let id = w_param & 0xffff;
                let notification = ((w_param >> 16) & 0xffff) as u16;
                if matches!(id, ID_ADD_FOLDER | ID_REMOVE_FOLDER) && notification == BN_CLICKED {
                    unsafe { configure_folder(hwnd, id == ID_REMOVE_FOLDER) };
                    return 0;
                }
                if let Some(state) = unsafe { state_mut(hwnd) } {
                    match (id, notification) {
                        (ID_FILE_EDIT | ID_CONTENT_EDIT, EN_CHANGE) => {
                            state.max_files = personalrag_v2::gui::GUI_FIRST_BATCH_FILES;
                            state.latest_request = state.next_request.saturating_add(1);
                            unsafe { schedule_search(hwnd) };
                        }
                        (
                            ID_PATH_CHECK | ID_CASE_CHECK | ID_WHOLE_WORD | ID_FILENAME_REGEX,
                            BN_CLICKED,
                        )
                        | (ID_MODE_COMBO, CBN_SELCHANGE) => {
                            state.max_files = personalrag_v2::gui::GUI_FIRST_BATCH_FILES;
                            unsafe { submit_search(hwnd, state) };
                        }
                        (ID_OPEN, BN_CLICKED) => unsafe { open_selected(state) },
                        (ID_REVEAL, BN_CLICKED) => unsafe { reveal_selected(state) },
                        (ID_RELOAD, BN_CLICKED) => {
                            let _ = state.content_worker.refresh.try_send(());
                            unsafe { submit_search(hwnd, state) };
                        }
                        (ID_MORE, BN_CLICKED) if state.more_results => {
                            state.max_files = state.max_files.saturating_mul(2);
                            unsafe { submit_search(hwnd, state) };
                        }
                        _ => {}
                    }
                }
                0
            }
            WM_TIMER if w_param == SEARCH_TIMER => {
                unsafe { KillTimer(hwnd, SEARCH_TIMER) };
                if let Some(state) = unsafe { state_mut(hwnd) } {
                    unsafe { submit_search(hwnd, state) };
                }
                0
            }
            WM_NOTIFY => {
                if let Some(state) = unsafe { state_mut(hwnd) } {
                    let header = unsafe { &*(l_param as *const NmHdr) };
                    if header.id_from == ID_RESULTS {
                        match header.code as i32 {
                            NM_DBLCLK | NM_RETURN => unsafe { open_selected(state) },
                            LVN_ITEMCHANGED => {
                                let event = unsafe { &*(l_param as *const NmListView) };
                                if event.item >= 0
                                    && event.new_state & LVIS_SELECTED != 0
                                    && event.old_state & LVIS_SELECTED == 0
                                {
                                    unsafe { update_preview(state, event.item as usize) };
                                }
                            }
                            _ => {}
                        }
                    }
                }
                0
            }
            WM_APP_CONTENT_STATUS => {
                let response = unsafe { Box::from_raw(l_param as *mut WorkerResponse) };
                if let Some(state) = unsafe { state_mut(hwnd) }
                    && let WorkerResponse::ContentStatus(status, completed) = *response
                {
                    unsafe { set_text(state.content_status, &status) };
                    if completed {
                        unsafe { submit_search(hwnd, state) };
                    }
                }
                0
            }
            WM_APP_CONTENT_SEARCH => {
                let response = unsafe { Box::from_raw(l_param as *mut WorkerResponse) };
                if let Some(state) = unsafe { state_mut(hwnd) }
                    && let WorkerResponse::ContentSearch(request, result) = *response
                    && request == state.latest_request
                {
                    let result = result.map(|(rows, more)| {
                        state.more_results = more;
                        rows
                    });
                    unsafe { apply_search_response(state, result) };
                }
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            WM_NCDESTROY => {
                let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppState;
                if !raw.is_null() {
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        drop(Box::from_raw(raw));
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    unsafe fn initialize_window(hwnd: Hwnd, args: GuiArgs) -> Result<AppState, String> {
        let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) as Hfont };
        let instance = unsafe { GetModuleHandleW(null()) };
        let static_class = wide("STATIC");
        let edit_class = wide("EDIT");
        let button_class = wide("BUTTON");
        let combo_class = wide("COMBOBOX");
        let list_class = wide("SysListView32");

        let file_label = unsafe {
            child(
                hwnd,
                instance,
                &static_class,
                "File / path",
                WS_CHILD | WS_VISIBLE,
                0,
            )
        };
        let file_edit = unsafe {
            child_with_id(
                hwnd,
                instance,
                &edit_class,
                "",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL,
                ID_FILE_EDIT,
            )
        }?;
        let path_check = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Full path",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX,
                ID_PATH_CHECK,
            )
        }?;
        let case_check = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Case sensitive",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX,
                ID_CASE_CHECK,
            )
        }?;
        let content_label = unsafe {
            child(
                hwnd,
                instance,
                &static_class,
                "Content",
                WS_CHILD | WS_VISIBLE,
                0,
            )
        };
        let content_edit = unsafe {
            child_with_id(
                hwnd,
                instance,
                &edit_class,
                "",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL,
                ID_CONTENT_EDIT,
            )
        }?;
        let mode_combo = unsafe {
            child_with_id(
                hwnd,
                instance,
                &combo_class,
                "",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST,
                ID_MODE_COMBO,
            )
        }?;
        for value in ["Literal", "Regex", "Wildcard"] {
            let value = wide(value);
            unsafe { SendMessageW(mode_combo, CB_ADDSTRING, 0, value.as_ptr() as Lparam) };
        }
        unsafe { SendMessageW(mode_combo, CB_SETCURSEL, 0, 0) };

        let open_button = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Open",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                ID_OPEN,
            )
        }?;
        let reveal_button = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Show in Explorer",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                ID_REVEAL,
            )
        }?;
        let reload_button = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Refresh",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                ID_RELOAD,
            )
        }?;
        let more_button = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "More",
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON,
                ID_MORE,
            )
        }?;
        let option_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP;
        let add_folder = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Add folder…",
                option_style | BS_PUSHBUTTON,
                ID_ADD_FOLDER,
            )
        }?;
        let remove_folder = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Remove folder…",
                option_style | BS_PUSHBUTTON,
                ID_REMOVE_FOLDER,
            )
        }?;
        let whole_word = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Whole word",
                option_style | BS_AUTOCHECKBOX,
                ID_WHOLE_WORD,
            )
        }?;
        let filename_regex = unsafe {
            child_with_id(
                hwnd,
                instance,
                &button_class,
                "Filename regex",
                option_style | BS_AUTOCHECKBOX,
                ID_FILENAME_REGEX,
            )
        }?;
        let results = unsafe {
            child_with_id(
                hwnd,
                instance,
                &list_class,
                "",
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_BORDER
                    | LVS_REPORT
                    | LVS_SINGLESEL
                    | LVS_SHOWSELALWAYS,
                ID_RESULTS,
            )
        }?;
        unsafe {
            SendMessageW(
                results,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                0,
                (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER | LVS_EX_GRIDLINES) as Lparam,
            );
        }
        unsafe { initialize_columns(results) };

        let preview = unsafe {
            child_with_id(
                hwnd,
                instance,
                &edit_class,
                "Select a result to preview the first logical hit.",
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_VSCROLL
                    | ES_MULTILINE
                    | ES_AUTOVSCROLL
                    | ES_READONLY,
                ID_PREVIEW,
            )
        }?;
        let status = unsafe {
            child_with_id(
                hwnd,
                instance,
                &static_class,
                "",
                WS_CHILD | WS_VISIBLE,
                ID_STATUS,
            )
        }?;
        let content_status = unsafe {
            child(
                hwnd,
                instance,
                &static_class,
                "Preparing content index…",
                WS_CHILD | WS_VISIBLE,
                0,
            )
        };

        for control in [
            file_label,
            content_label,
            file_edit,
            path_check,
            case_check,
            content_edit,
            mode_combo,
            open_button,
            reveal_button,
            reload_button,
            more_button,
            add_folder,
            remove_folder,
            whole_word,
            filename_regex,
            results,
            preview,
            status,
            content_status,
        ] {
            unsafe { SendMessageW(control, WM_SETFONT, font as Wparam, TRUE as Lparam) };
        }

        let state = AppState {
            file_label,
            content_label,
            file_edit,
            content_edit,
            path_check,
            case_check,
            mode_combo,
            results,
            preview,
            status,
            content_status,
            open_button,
            reveal_button,
            reload_button,
            more_button,
            add_folder,
            remove_folder,
            whole_word,
            filename_regex,
            more_results: false,
            content_worker: DesktopContent::start(
                hwnd,
                args.root.clone(),
                args.store.clone(),
                args.extractor,
            ),
            showing_content: false,
            root: args.root,
            store: args.store,
            next_request: 0,
            latest_request: 0,
            max_files: personalrag_v2::gui::GUI_FIRST_BATCH_FILES,
            rows: Vec::new(),
        };
        Ok(state)
    }

    struct DesktopContent {
        search: Sender<(u64, GuiSearchRequest, bool, bool)>,
        refresh: mpsc::SyncSender<()>,
        stop: Arc<AtomicBool>,
    }

    impl DesktopContent {
        fn start(hwnd: Hwnd, root: PathBuf, store: PathBuf, extractor: ExtractorConfig) -> Self {
            let hwnd = hwnd as usize;
            let (search, receiver) = mpsc::channel::<(u64, GuiSearchRequest, bool, bool)>();
            let (refresh, requests) = mpsc::sync_channel(1);
            let stop = Arc::new(AtomicBool::new(false));
            let writer_stop = Arc::clone(&stop);
            let search_store = store.clone();
            thread::spawn(move || {
                let mut index = None;
                while let Ok(mut request) = receiver.recv() {
                    while let Ok(newer) = receiver.try_recv() {
                        request = newer;
                    }
                    let (id, query, regex, whole_word) = request;
                    let result = (|| {
                        if index.is_none() {
                            index = Some(ContentIndex::open(&search_store)?);
                        }
                        let index = index.as_mut().expect("search connection");
                        index.refresh()?;
                        if query.content_query.is_empty() {
                            index.search_names(&query, regex, whole_word)
                        } else {
                            index.search(&query, regex)
                        }
                    })()
                    .map_err(|error| error.to_string());
                    post_worker_response(
                        hwnd as Hwnd,
                        WM_APP_CONTENT_SEARCH,
                        WorkerResponse::ContentSearch(id, result),
                    );
                }
            });
            thread::spawn(move || {
                while !writer_stop.load(Ordering::Relaxed) {
                    let publish = |message: String, completed| {
                        post_worker_response(
                            hwnd as Hwnd,
                            WM_APP_CONTENT_STATUS,
                            WorkerResponse::ContentStatus(message, completed),
                        )
                    };
                    publish("Indexing files and content…".into(), false);
                    let result =
                        scan::scan_content(&root, &store, &extractor, &writer_stop, &publish);
                    let interval = match result {
                        Ok(true) => Duration::from_secs(180),
                        Ok(false) => Duration::from_secs(20),
                        Err(error) => {
                            publish(format!("Content index paused: {error}"), false);
                            Duration::from_secs(20)
                        }
                    };
                    if matches!(
                        requests.recv_timeout(interval),
                        Err(mpsc::RecvTimeoutError::Disconnected)
                    ) {
                        break;
                    }
                }
            });
            Self {
                search,
                refresh,
                stop,
            }
        }
    }

    impl Drop for DesktopContent {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn post_worker_response(hwnd: Hwnd, message: Uint, response: WorkerResponse) {
        let raw = Box::into_raw(Box::new(response));
        let ok = unsafe { PostMessageW(hwnd, message, 0, raw as Lparam) };
        if ok == 0 {
            unsafe { drop(Box::from_raw(raw)) };
        }
    }

    unsafe fn schedule_search(hwnd: Hwnd) {
        unsafe {
            KillTimer(hwnd, SEARCH_TIMER);
            SetTimer(hwnd, SEARCH_TIMER, SEARCH_DEBOUNCE_MS, null_mut());
        }
    }

    unsafe fn configure_folder(hwnd: Hwnd, remove: bool) {
        use std::os::windows::ffi::OsStringExt;
        let title = wide(if remove {
            "Choose a registered folder to remove from the index"
        } else {
            "Choose a folder to include in the index"
        });
        let mut display_name = [0_u16; 260];
        let mut info = BrowseInfo {
            owner: hwnd,
            root: null(),
            display_name: display_name.as_mut_ptr(),
            title: title.as_ptr(),
            flags: 0x0001 | 0x0040,
            callback: null(),
            parameter: 0,
            image: 0,
        };
        if unsafe { CoInitializeEx(null_mut(), 2) } < 0 {
            if let Some(state) = unsafe { state(hwnd) } {
                unsafe { set_text(state.status, "Could not initialize the folder picker.") };
            }
            return;
        }
        let item = unsafe { SHBrowseForFolderW(&mut info) };
        let mut path = vec![0_u16; 32_768];
        let selected = !item.is_null()
            && unsafe { SHGetPathFromIDListEx(item, path.as_mut_ptr(), path.len() as u32, 0) } != 0;
        unsafe {
            CoTaskMemFree(item);
            CoUninitialize();
        }
        if !selected {
            return;
        }
        let Some(state) = (unsafe { state(hwnd) }) else {
            return;
        };
        let length = path.iter().position(|ch| *ch == 0).unwrap_or(path.len());
        let path = PathBuf::from(std::ffi::OsString::from_wide(&path[..length]));
        let result = (|| -> std::io::Result<_> {
            let mut folders = scan::folders(&state.store)?;
            if remove {
                let Some(i) = folders.iter().position(|folder| *folder == path) else {
                    return Ok("This folder is not registered as an extra scope.");
                };
                folders.remove(i);
            } else {
                if path == state.root || folders.contains(&path) {
                    return Ok("This folder is already in scope.");
                }
                folders.push(path);
            }
            scan::save_folders(&state.store, &folders)?;
            let _ = state.content_worker.refresh.try_send(());
            Ok(if remove {
                "Folder removed. Index refresh queued."
            } else {
                "Folder added. Index refresh queued."
            })
        })();
        unsafe {
            set_text(
                state.status,
                &result.map_or_else(|error| error.to_string(), str::to_owned),
            )
        };
    }

    unsafe fn submit_search(hwnd: Hwnd, state: &mut AppState) {
        unsafe { KillTimer(hwnd, SEARCH_TIMER) };
        state.next_request = state.next_request.saturating_add(1);
        let request_id = state.next_request;
        state.latest_request = request_id;
        let request = GuiSearchRequest {
            file_query: unsafe { get_text(state.file_edit) },
            content_query: unsafe { get_text(state.content_edit) },
            file_scope: if unsafe { SendMessageW(state.path_check, BM_GETCHECK, 0, 0) }
                == BST_CHECKED
            {
                GuiFileScope::FullPath
            } else {
                GuiFileScope::Filename
            },
            content_mode: match unsafe { SendMessageW(state.mode_combo, CB_GETCURSEL, 0, 0) } {
                1 => GuiContentMode::Regex,
                2 => GuiContentMode::Wildcard,
                _ => GuiContentMode::Literal,
            },
            case_sensitive: unsafe { SendMessageW(state.case_check, BM_GETCHECK, 0, 0) }
                == BST_CHECKED,
            max_files: state.max_files,
        };
        state.showing_content = !request.content_query.is_empty();
        state.more_results = false;
        let filename_regex =
            unsafe { SendMessageW(state.filename_regex, BM_GETCHECK, 0, 0) } == BST_CHECKED;
        let whole_word =
            unsafe { SendMessageW(state.whole_word, BM_GETCHECK, 0, 0) } == BST_CHECKED;
        let label = if state.showing_content {
            "Searching saved content…"
        } else {
            "Searching file index…"
        };
        unsafe { set_text(state.status, label) };
        if state
            .content_worker
            .search
            .send((request_id, request, filename_regex, whole_word))
            .is_err()
        {
            unsafe { apply_search_response(state, Err("Search worker is not available".into())) };
        }
    }

    unsafe fn apply_search_response(
        state: &mut AppState,
        result: Result<GuiSearchResponse, String>,
    ) {
        match result {
            Ok(response) => {
                state.rows = response.rows;
                unsafe { fill_results(state) };
                let elapsed_us = response.stats.elapsed.as_secs_f64() * 1_000_000.0;
                let time_str = if elapsed_us < 1000.0 {
                    format!("{:.0} us", elapsed_us)
                } else {
                    format!("{:.2} ms", elapsed_us / 1000.0)
                };
                let more = if state.more_results {
                    " · More available"
                } else {
                    ""
                };
                let index = if state.showing_content {
                    "Saved content"
                } else {
                    "File index"
                };
                unsafe {
                    set_text(
                        state.status,
                        &format!(
                            "{} results · {time_str} · {index}{more}",
                            response.stats.returned_files
                        ),
                    )
                };
            }
            Err(error) => {
                state.rows.clear();
                unsafe {
                    SendMessageW(state.results, LVM_DELETEALLITEMS, 0, 0);
                    set_text(state.preview, "");
                    set_text(state.status, &format!("Search failed: {error}"));
                }
            }
        }
    }

    unsafe fn fill_results(state: &AppState) {
        unsafe { SendMessageW(state.results, LVM_DELETEALLITEMS, 0, 0) };
        for (index, row) in state.rows.iter().enumerate() {
            let matches = if row.matches.is_empty() {
                String::new()
            } else {
                row.visible_match_count().to_string()
            };
            let values = [
                row.name.clone(),
                row.relative_path.to_string_lossy().into_owned(),
                matches,
                row.primary_location().to_string(),
                format_file_size(row.size),
                format_modified_ns_utc(row.modified_ns),
            ];
            unsafe { insert_list_row(state.results, index as i32, &values) };
        }
        if let Some(first) = state.rows.first() {
            unsafe { set_text(state.preview, first.primary_preview()) };
        } else {
            unsafe { set_text(state.preview, "") };
        }
    }

    unsafe fn update_preview(state: &AppState, index: usize) {
        if let Some(row) = state.rows.get(index) {
            unsafe { set_text(state.preview, row.primary_preview()) };
        }
    }

    unsafe fn open_selected(state: &AppState) {
        let Some(row) = (unsafe { selected_row(state) }) else {
            return;
        };
        let operation = wide("open");
        let path = path_wide(&row.absolute_path);
        unsafe {
            ShellExecuteW(
                null_mut(),
                operation.as_ptr(),
                path.as_ptr(),
                null(),
                null(),
                SW_SHOW,
            );
        }
    }

    unsafe fn reveal_selected(state: &AppState) {
        let Some(row) = (unsafe { selected_row(state) }) else {
            return;
        };
        let explorer = wide("explorer.exe");
        let path = row.absolute_path.to_string_lossy();
        let params = wide(&format!("/select,\"{path}\""));
        unsafe {
            ShellExecuteW(
                null_mut(),
                null(),
                explorer.as_ptr(),
                params.as_ptr(),
                null(),
                SW_SHOW,
            );
        }
    }

    unsafe fn selected_row(state: &AppState) -> Option<&GuiResultRow> {
        let index =
            unsafe { SendMessageW(state.results, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED) };
        usize::try_from(index)
            .ok()
            .and_then(|index| state.rows.get(index))
    }

    unsafe fn initialize_columns(list: Hwnd) {
        for (index, (name, width)) in [
            ("Name", 190),
            ("Path", 470),
            ("Hits", 65),
            ("Location", 135),
            ("Size", 95),
            ("Modified (UTC)", 155),
        ]
        .into_iter()
        .enumerate()
        {
            let mut text = wide(name);
            let mut column = LvColumnW {
                mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
                fmt: LVCFMT_LEFT,
                cx: width,
                text: text.as_mut_ptr(),
                text_max: text.len() as i32,
                sub_item: index as i32,
                image: 0,
                order: index as i32,
                min_width: 0,
                default_width: 0,
                ideal_width: 0,
            };
            unsafe {
                SendMessageW(
                    list,
                    LVM_INSERTCOLUMNW,
                    index,
                    (&mut column as *mut LvColumnW) as Lparam,
                );
            }
        }
    }

    unsafe fn insert_list_row(list: Hwnd, row: i32, values: &[String; 6]) {
        for (sub_item, value) in values.iter().enumerate() {
            let mut text = wide(value);
            let mut item = LvItemW {
                mask: LVIF_TEXT,
                item: row,
                sub_item: sub_item as i32,
                state: 0,
                state_mask: 0,
                text: text.as_mut_ptr(),
                text_max: text.len() as i32,
                image: 0,
                l_param: 0,
                indent: 0,
                group_id: 0,
                columns: 0,
                columns_ptr: null_mut(),
                column_formats: null_mut(),
                group: 0,
            };
            unsafe {
                SendMessageW(
                    list,
                    if sub_item == 0 {
                        LVM_INSERTITEMW
                    } else {
                        LVM_SETITEMW
                    },
                    0,
                    (&mut item as *mut LvItemW) as Lparam,
                );
            }
        }
    }

    unsafe fn layout(hwnd: Hwnd, state: &AppState) {
        let mut rect = Rect {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return;
        }
        let width = (rect.right - rect.left).max(760);
        let height = (rect.bottom - rect.top).max(520);
        let margin = 10;
        let label = 72;
        let row_h = 27;
        let controls_right = 245;
        let edit_w = (width - margin * 2 - label - controls_right).max(240);
        let edit_x = margin + label;
        unsafe {
            move_control(state.file_label, margin, margin + 5, label - 4, row_h);
            move_control(state.content_label, margin, margin + 39, label - 4, row_h);
            move_control(state.file_edit, edit_x, margin, edit_w, row_h);
            move_control(state.path_check, edit_x + edit_w + 8, margin + 2, 88, row_h);
            move_control(
                state.case_check,
                edit_x + edit_w + 98,
                margin + 2,
                125,
                row_h,
            );
            move_control(state.content_edit, edit_x, margin + 34, edit_w, row_h);
            move_control(state.mode_combo, edit_x + edit_w + 8, margin + 34, 110, 180);
            move_control(state.open_button, margin, margin + 70, 72, 28);
            move_control(state.reveal_button, margin + 80, margin + 70, 128, 28);
            move_control(state.reload_button, margin + 216, margin + 70, 105, 28);
            move_control(state.more_button, margin + 329, margin + 70, 72, 28);
            move_control(state.add_folder, margin + 409, margin + 70, 94, 28);
            move_control(state.remove_folder, margin + 511, margin + 70, 106, 28);
            move_control(state.whole_word, margin + 622, margin + 70, 95, 28);
            move_control(
                state.filename_regex,
                edit_x + edit_w + 124,
                margin + 34,
                110,
                28,
            );
        }

        let status_h = 22;
        let preview_h = (height / 5).clamp(105, 180);
        let list_top = margin + 106;
        let status_y = height - status_h * 2 - margin;
        let preview_y = status_y - preview_h - 6;
        let list_h = (preview_y - list_top - 6).max(120);
        unsafe {
            move_control(state.results, margin, list_top, width - margin * 2, list_h);
            move_control(
                state.preview,
                margin,
                preview_y,
                width - margin * 2,
                preview_h,
            );
            move_control(state.status, margin, status_y, width - margin * 2, status_h);
            move_control(
                state.content_status,
                margin,
                status_y + status_h,
                width - margin * 2,
                status_h,
            );
            SendMessageW(
                state.results,
                LVM_SETCOLUMNWIDTH,
                1,
                (width - 700).max(260) as Lparam,
            );
        }
    }

    unsafe fn child(
        parent: Hwnd,
        instance: Hinstance,
        class: &[u16],
        text: &str,
        style: Dword,
        id: usize,
    ) -> Hwnd {
        let text = wide(text);
        unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                text.as_ptr(),
                style,
                0,
                0,
                10,
                10,
                parent,
                id as Hmenu,
                instance,
                null_mut(),
            )
        }
    }

    unsafe fn child_with_id(
        parent: Hwnd,
        instance: Hinstance,
        class: &[u16],
        text: &str,
        style: Dword,
        id: usize,
    ) -> Result<Hwnd, String> {
        let hwnd = unsafe { child(parent, instance, class, text, style, id) };
        if hwnd.is_null() {
            Err(last_error("CreateWindowExW child"))
        } else {
            Ok(hwnd)
        }
    }

    unsafe fn move_control(hwnd: Hwnd, x: i32, y: i32, width: i32, height: i32) {
        unsafe { MoveWindow(hwnd, x, y, width.max(1), height.max(1), TRUE) };
    }

    unsafe fn state(hwnd: Hwnd) -> Option<&'static AppState> {
        let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const AppState;
        unsafe { raw.as_ref() }
    }

    unsafe fn state_mut(hwnd: Hwnd) -> Option<&'static mut AppState> {
        let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppState;
        unsafe { raw.as_mut() }
    }

    unsafe fn set_text(hwnd: Hwnd, value: &str) {
        let value = wide(value);
        unsafe { SetWindowTextW(hwnd, value.as_ptr()) };
    }

    unsafe fn get_text(hwnd: Hwnd) -> String {
        let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
        let mut buffer = vec![0_u16; len + 1];
        unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
        String::from_utf16_lossy(&buffer[..len])
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[cfg(target_os = "windows")]
    fn path_wide(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    #[cfg(all(windows, not(target_os = "windows")))]
    fn path_wide(path: &Path) -> Vec<u16> {
        path.to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    fn last_error(context: &str) -> String {
        format!("{context} failed: {}", std::io::Error::last_os_error())
    }
}
