//! Hot-path bindings for the native Neovim 0.11 through 0.14 APIs.
//!
//! nvim-oxi 0.6 still assumes older signatures for several calls. In
//! particular, nvim_call_function now takes a leading channel ID. Use
//! typed bindings for frequent reads, scans and rendering. Registration
//! and infrequent operations use Neovim's public API via Rust's mlua
//! bindings, avoiding dependencies on additional private keyset layouts.
//!
//! # Safety contract (every `unsafe` in this module)
//!
//! Native calls, host symbol lookup and zeroed keysets rely on the
//! following invariants.
//!
//! * **ABI** - the extern declarations match 0.13/0.14. Older Neovim hosts
//!   use the signatures and mask offsets selected by `initialize`
//!   (checked against the corresponding generated API headers), and
//!   every `KeyDict_*` layout is pinned by the compile-time `size_of!` /
//!   `offset_of!` assertions below. Only fields shared by all supported
//!   versions are assigned. Extra trailing fields remain zero.
//! * **String args** - passed as `CStr { data, size }` from `cstr()`, whose
//!   backing `CString` is bound to a local guard (`_guard`/`_g`/...) that lives
//!   until the end of the function, i.e. past the call, so `data` stays valid,
//!   NUL-terminated and `size` bytes long for the whole call.
//! * **Borrowed arrays** - `CArray::borrow` is a non-owning view of a live
//!   `nvim_oxi::Array` that outlives the call; the view has no `Drop`, so nvim's
//!   read of it cannot double-free.
//! * **Return objects** - with a null arena, Neovim uses direct allocation
//!   for owned data. Variable getters require an arena and may also borrow
//!   the original strings from a Vim dictionary. Never drop these as owned
//!   oxi objects. Only release copies with documented ownership.
//! * **Error out-param** - `&mut err` points to a valid `CError` (etype -1 =
//!   none) that only nvim writes. Where exported, `api_clear_error` frees
//!   `err.msg` on drop, including for frequently absent buffer variables.
//! * **Channel / threading** - `LUA_INTERNAL_CALL` marks the call in-process,
//!   which is correct because this code only runs on nvim's main thread inside a
//!   Lua / autocmd / keymap / user-command callback (nvim's API is
//!   main-thread-only, and the plugin never spawns threads).
//! * **`mem::zeroed` keysets** - every `KeyDict_*` is `#[repr(C)]` and all-zero
//!   is a valid value: `is_set = 0` (so nvim reads no optional field), bools
//!   false, ints 0, `CStr { null, 0 }` (nvim's empty `String`), and an `Object`
//!   type-tag of 0 == `kObjectTypeNil`. Optional fields are only read when we
//!   explicitly set their `is_set` bit.

use std::ffi::{c_char, c_void, CString};
use std::ptr;

use nvim_oxi::conversion::FromObject;
use nvim_oxi::{Array, Dictionary, Object, ObjectKind};

/// `LUA_INTERNAL_CALL` = `(1<<63) + 1` (defs.h: INTERNAL_CALL_MASK, VIML/LUA).
const LUA_INTERNAL_CALL: u64 = (1u64 << 63) + 1;

// --- repr(C) primitives matching Neovim's layout ---------------------------

/// Neovim `String` = `{ char *data; size_t size; }`.
#[repr(C)]
#[derive(Clone, Copy)]
struct CStr {
    data: *const c_char,
    size: usize,
}

/// Neovim `Error` = `{ ErrorType type; char *msg; }`, `kErrorTypeNone == -1`.
#[repr(C)]
struct CError {
    etype: i32,
    msg: *mut c_char,
}

// 0.13 added a channel ID to nvim_call_function and changed both the return
// value and the arguments of nvim_set_option_value. Resolve the old entry
// points with their own signatures. Selecting at module load lets the same
// binary run on both sides of the ABI change.
struct Legacy {
    v11: bool,
    call: unsafe extern "C" fn(CStr, CArray, *mut c_void, *mut CError) -> Object,
    set: unsafe extern "C" fn(u64, CStr, Object, *const KeyDictOption, *mut CError),
}

static LEGACY: std::sync::OnceLock<Legacy> = std::sync::OnceLock::new();

pub(crate) fn before_nvim_013() -> bool {
    LEGACY.get().is_some()
}

pub(crate) fn is_nvim_011() -> bool {
    LEGACY.get().is_some_and(|v| v.v11)
}

pub(crate) fn initialize(funcs: &mlua::Table) -> mlua::Result<()> {
    use mlua::{Error, ObjectLike};
    let has = |feature: &str| funcs.call_function::<i64>("has", feature);
    if has("nvim-0.13")? != 0 {
        return Ok(());
    }
    if has("nvim-0.11")? == 0 {
        return Err(Error::runtime("matchup-rs requires Neovim 0.11 or newer"));
    }
    let v11 = has("nvim-0.12")? == 0;
    #[cfg(unix)]
    let host = libloading::os::unix::Library::this();
    #[cfg(windows)]
    let host = libloading::os::windows::Library::this().map_err(Error::external)?;
    // SAFETY: the running executable stays loaded until process exit. Both
    // signatures match the generated 0.11 and 0.12 headers. No newer call
    // signature is used on those hosts.
    let legacy = unsafe {
        Legacy {
            v11,
            call: *host.get(b"nvim_call_function\0").map_err(Error::external)?,
            set: *host
                .get(b"nvim_set_option_value\0")
                .map_err(Error::external)?,
        }
    };
    let _ = LEGACY.set(legacy);
    Ok(())
}

// Neovim's allocation helpers are private and not exported by every build.
// Resolve them once from the host. If absent, keep oxi's normal ownership
// behavior instead of assuming that Rust and Neovim share an allocator.
#[derive(Default)]
struct Cleanup {
    free_string: Option<unsafe extern "C" fn(nvim_oxi::String)>,
    clear_error: Option<unsafe extern "C" fn(*mut CError)>,
    free_blocks: Option<unsafe extern "C" fn(*mut c_void)>,
}

fn cleanup() -> &'static Cleanup {
    static HELPERS: std::sync::OnceLock<Cleanup> = std::sync::OnceLock::new();
    HELPERS.get_or_init(|| {
        #[cfg(unix)]
        let host = libloading::os::unix::Library::this();
        #[cfg(windows)]
        let Ok(host) = libloading::os::windows::Library::this() else {
            return Cleanup::default();
        };
        // SAFETY: these are Neovim's API and memory.c signatures. The
        // executable containing them stays loaded for the process lifetime.
        unsafe {
            Cleanup {
                free_string: host.get(b"api_free_string\0").ok().map(|f| *f),
                clear_error: host.get(b"api_clear_error\0").ok().map(|f| *f),
                free_blocks: host.get(b"arena_mem_free\0").ok().map(|f| *f),
            }
        }
    })
}

impl Drop for CError {
    fn drop(&mut self) {
        if self.is_err() {
            if let Some(clear) = cleanup().clear_error {
                // SAFETY: only Neovim writes this non-Copy error and its
                // allocated message is still owned by this value.
                unsafe { clear(self) };
            }
        }
    }
}

/// # Safety
/// `value` must be a uniquely owned string allocated by Neovim. Variable
/// getters can reuse string storage owned by Neovim.
unsafe fn copy_result(value: nvim_oxi::String) -> String {
    let result = value.to_string_lossy().into_owned();
    if let Some(free) = cleanup().free_string {
        // SAFETY: Neovim allocated the result and the owned copy is separate.
        unsafe { free(value) };
    }
    result
}

/// Deliver each line to `consume` while Neovim's copy is still live.
pub(crate) fn read_lines(
    buf: &nvim_oxi::api::Buffer,
    range: std::ops::Range<usize>,
    mut consume: impl FnMut(&[u8]),
) -> Option<()> {
    let free = cleanup().free_string;
    for line in buf.get_lines(range, true).ok()? {
        consume(line.as_bytes());
        if let Some(free) = free {
            // SAFETY: oxi 0.6 passes a null arena and Lua state. Neovim's
            // push_linestr returns a fresh xmemdupz per nonempty line and a
            // null String for empty lines. The iterator transfers ownership,
            // and consume cannot retain the borrowed bytes.
            unsafe { free(line) };
        }
    }
    Some(())
}

impl CError {
    const fn new() -> Self {
        CError {
            etype: -1,
            msg: ptr::null_mut(),
        }
    }
    fn is_err(&self) -> bool {
        self.etype != -1
    }
}

/// Neovim `Array` (kvec) = `{ size_t size; size_t capacity; Object *items; }`.
/// Borrowed view: no `Drop`, so the owning `nvim_oxi::Array` stays in charge.
#[repr(C)]
#[derive(Clone, Copy)]
struct CArray {
    size: usize,
    capacity: usize,
    items: *const Object,
}

impl CArray {
    fn borrow(a: &Array) -> CArray {
        CArray {
            size: a.len(),
            capacity: a.len(),
            items: a.as_ptr(),
        }
    }
}

/// Shared prefix of the generated set_extmark keysets. After virt_text_pos
/// the layouts differ between releases, so reserve the rest of the largest
/// (0.13/0.14) layout as zero-filled storage. The only option selected in
/// this tail is undo_restore, whose desired value is false in every version.
#[repr(C)]
struct KeyDictSetExtmark {
    is_set: u64,
    id: i64,
    end_line: i64,
    end_row: i64,
    end_col: i64,
    hl_group: Object,
    virt_text: CArray,
    virt_text_pos: CStr,
    tail: [u64; 31],
}

const OPTIDX_EXTMARK_END_COL: u64 = 7;
const OPTIDX_EXTMARK_HL_GROUP: u64 = 12;
const OPTIDX_EXTMARK_VIRT_TEXT: u64 = 16;
const OPTIDX_EXTMARK_UNDO_RESTORE: u64 = 21;
const OPTIDX_EXTMARK_VIRT_TEXT_POS: u64 = 26;
const _: () = assert!(std::mem::size_of::<KeyDictSetExtmark>() == 360);
const _: () = assert!(std::mem::offset_of!(KeyDictSetExtmark, end_col) == 32);
const _: () = assert!(std::mem::offset_of!(KeyDictSetExtmark, hl_group) == 40);
const _: () = assert!(std::mem::offset_of!(KeyDictSetExtmark, virt_text) == 72);
const _: () = assert!(std::mem::offset_of!(KeyDictSetExtmark, virt_text_pos) == 96);
const _: () = assert!(std::mem::offset_of!(KeyDictSetExtmark, tail) == 112);

fn extmark_bit(index: u64) -> u64 {
    // In 0.11 the mask omitted _subpriority. It precedes the undo_restore
    // and virt_text_pos bits but follows end_col, hl_group and virt_text.
    1 << (index - u64::from(index >= OPTIDX_EXTMARK_UNDO_RESTORE && is_nvim_011()))
}

/// `KeyDict_option` (keysets_defs.h:171-180).
#[repr(C)]
struct KeyDictOption {
    is_set: u64,
    scope: CStr,
    win: i32,
    buf: i32,
    // Older versions have filetype here, newer ones have tab and more
    // string options. No option past the shared prefix is set.
    tail: [u64; 6],
}
const OPTIDX_OPTION_BUF: u64 = 1;
const OPTIDX_OPTION_WIN: u64 = 3;
const OPTIDX_OPTION_SCOPE: u64 = 4;

fn option_bit(index: u64) -> u64 {
    // 0.13 added tab just before win and scope in the generated mask.
    1 << (index - u64::from(index >= OPTIDX_OPTION_WIN && before_nvim_013()))
}

const _: () = assert!(std::mem::size_of::<Object>() == 32);
const _: () = assert!(std::mem::size_of::<CStr>() == 16);
const _: () = assert!(std::mem::size_of::<KeyDictOption>() == 80);
const _: () = assert!(std::mem::offset_of!(KeyDictOption, buf) == 28);

// SAFETY: these declarations mirror nvim 0.13's exported C ABI (checked against
// the generated api headers, with every KeyDict_* layout pinned by the asserts
// above). Calling them is `unsafe`; each wrapper below upholds the module-level
// Safety contract - CStr/array args backed by locals that outlive the call, a
// valid `&mut` error out-param, scoped arena where required (see above),
// main-thread only, and LUA_INTERNAL_CALL where a channel id is taken.
unsafe extern "C" {
    fn nvim_command(cmd: CStr, err: *mut CError);
    fn nvim_feedkeys(keys: CStr, mode: CStr, escape_ks: bool);
    fn nvim_get_mode(arena: *mut c_void) -> Dictionary;
    fn nvim_strwidth(text: CStr, err: *mut CError) -> i64;
    fn nvim_eval(expr: CStr, arena: *mut c_void, err: *mut CError) -> Object;
    fn nvim_call_function(
        channel_id: u64,
        name: CStr,
        args: CArray,
        arena: *mut c_void,
        err: *mut CError,
    ) -> Object;
    fn nvim_get_option_value(name: CStr, opts: *const KeyDictOption, err: *mut CError) -> Object;
    // 0.13 sig: (channel_id, name, value, opts, arena, err) -> Object. oxi 0.6
    // declares this against v0.10 (no `arena`, `void` return) -> ABI-broken here.
    fn nvim_set_option_value(
        channel_id: u64,
        name: CStr,
        value: Object,
        opts: *const KeyDictOption,
        arena: *mut ApiArena,
        err: *mut CError,
    ) -> Object;
    fn nvim_get_var(name: CStr, arena: *mut ApiArena, err: *mut CError) -> Object;
    fn nvim_get_vvar(name: CStr, arena: *mut ApiArena, err: *mut CError) -> Object;
    fn nvim_buf_get_var(buf: i32, name: CStr, arena: *mut ApiArena, err: *mut CError) -> Object;
    fn nvim_buf_set_extmark(
        buf: i32,
        ns_id: i64,
        line: i64,
        col: i64,
        opts: *mut KeyDictSetExtmark,
        err: *mut CError,
    ) -> i64;
}

/// Compute display width without leaking an oxi string per non-ASCII glyph.
pub(crate) fn strwidth(text: &str) -> Option<usize> {
    let (_guard, text) = cstr(text)?;
    let mut err = CError::new();
    // SAFETY: `text` is borrowed from `_guard` for this synchronous call.
    let width = unsafe { nvim_strwidth(text, &mut err) };
    (!err.is_err()).then_some(width as usize)
}

/// Borrow static, NUL-terminated arguments without allocating an oxi string.
pub(crate) fn literal(s: &'static std::ffi::CStr) -> Object {
    // SAFETY: this literal is valid for the process lifetime, including NUL.
    Object::from(unsafe { nvim_oxi::String::from_raw_parts(s.as_ptr(), s.to_bytes().len()) })
}

impl KeyDictSetExtmark {
    fn transient() -> Self {
        // SAFETY: the zeroed Object represents nil. All other fields admit zero.
        let mut opts: Self = unsafe { std::mem::zeroed() };
        // Highlights are recomputed on edits. Recording them in a pending
        // undo block can accumulate two saved positions per mark per redraw.
        opts.is_set = extmark_bit(OPTIDX_EXTMARK_UNDO_RESTORE);
        opts
    }

    fn set(&mut self, buf: i32, ns: u32, row: usize, col: usize) {
        let mut err = CError::new();
        // SAFETY: the layout is checked above. The argument arrays are kept
        // alive by the calling wrapper. Neovim copies any text it retains.
        unsafe { nvim_buf_set_extmark(buf, ns.into(), row as i64, col as i64, self, &mut err) };
    }
}

pub(crate) fn add_highlight(
    buf: i32,
    ns: u32,
    group: &'static std::ffi::CStr,
    row: usize,
    cols: std::ops::Range<usize>,
) {
    let mut opts = KeyDictSetExtmark::transient();
    opts.is_set |= extmark_bit(OPTIDX_EXTMARK_END_COL) | extmark_bit(OPTIDX_EXTMARK_HL_GROUP);
    opts.end_col = cols.end as i64;
    opts.hl_group = literal(group);
    opts.set(buf, ns, row, cols.start);
}

pub(crate) fn add_overlay(
    buf: i32,
    ns: u32,
    group: &'static std::ffi::CStr,
    row: usize,
    col: usize,
    text: &str,
) {
    let Ok(storage) = CString::new(text) else {
        return;
    };
    // SAFETY: storage stays live until the borrowed chunks have been copied.
    let content = unsafe { nvim_oxi::String::from_raw_parts(storage.as_ptr(), text.len()) };
    let chunk = Array::from_iter([Object::from(content), literal(group)]);
    let chunks = Array::from_iter([Object::from(chunk)]);
    let mut opts = KeyDictSetExtmark::transient();
    opts.is_set |=
        extmark_bit(OPTIDX_EXTMARK_VIRT_TEXT) | extmark_bit(OPTIDX_EXTMARK_VIRT_TEXT_POS);
    opts.virt_text = CArray::borrow(&chunks);
    opts.virt_text_pos = CStr {
        data: c"overlay".as_ptr(),
        size: c"overlay".to_bytes().len(),
    };
    opts.set(buf, ns, row, col);
}

// --- safe wrappers ---------------------------------------------------------

fn cstr(s: &str) -> Option<(CString, CStr)> {
    let c = CString::new(s).ok()?;
    let cs = CStr {
        data: c.as_ptr(),
        size: s.len(),
    };
    Some((c, cs))
}

/// Execute a non-remapped selection or motion synchronously. Keep the
/// command in Rust-owned storage until Neovim finishes executing it.
pub(crate) fn normal(keys: &str) {
    let Some((_storage, command)) = cstr(&format!("normal! {keys}")) else {
        return;
    };
    // SAFETY: the command borrows _storage for this call. The owned
    // error, if any, is cleared on return.
    unsafe { nvim_command(command, &mut CError::new()) };
}

/// Cancel an unsuccessful operator before returning to normal mode. Otherwise
/// a forced characterwise or linewise motion can still delete text even if
/// the cursor did not move. Insert the cancellation before any queued keys.
pub(crate) fn cancel_operator() {
    if get_mode_full().is_some_and(|mode| mode.starts_with("no")) {
        feed_keys("\x1c\x1e\x1b", c"nix");
    }
}

/// Feed a literal, non-remapped key sequence without retaining key strings.
pub(crate) fn feed_keys(keys: &str, mode: &'static std::ffi::CStr) {
    let Some((_keys, keys)) = cstr(keys) else {
        return;
    };
    let mode = CStr {
        data: mode.as_ptr(),
        size: mode.to_bytes().len(),
    };
    // SAFETY: Neovim copies both arguments before returning.
    unsafe { nvim_feedkeys(keys, mode, false) };
}

/// Native `nvim_eval` - ONLY for the genuinely-arbitrary vimscript expressions
/// (expression-valued `b:match_words`, raw `b:match_skip`, linewise-op config).
/// Everything else uses a dedicated native call.
pub fn eval(expr: &str) -> Option<Object> {
    let (_guard, cexpr) = cstr(expr)?;
    let mut err = CError::new();
    // SAFETY: module contract; `cexpr` is backed by `_guard` (outlives the
    // call), `err` is a valid &mut and the returned Object owns its data.
    let obj = unsafe { nvim_eval(cexpr, ptr::null_mut(), &mut err) };
    if err.is_err() {
        return None;
    }
    Some(obj)
}

pub(crate) fn eval_string(expr: &str) -> Option<String> {
    let value = nvim_oxi::String::try_from(eval(expr)?).ok()?;
    // SAFETY: nvim_eval copies the result with vim_to_object(..., false).
    Some(unsafe { copy_result(value) })
}

pub fn eval_as<V: FromObject>(expr: &str) -> Option<V> {
    let obj = eval(expr)?;
    V::from_object(obj).ok()
}

/// Native `nvim_call_function` (correct 0.13 signature with leading
/// channel_id). `args` is borrowed for the duration of the call.
pub fn call_function(name: &str, args: &Array) -> Option<Object> {
    let (_guard, cname) = cstr(name)?;
    let cargs = CArray::borrow(args);
    let mut err = CError::new();
    // SAFETY: module contract; `cname` is backed by `_guard`, `cargs` borrows
    // the live `args` Array (non-owning view, no Drop), `err` is a valid &mut,
    // arena null so the returned Object owns nvim's allocation.
    let obj = unsafe {
        match LEGACY.get() {
            Some(v) => (v.call)(cname, cargs, ptr::null_mut(), &mut err),
            None => nvim_call_function(LUA_INTERNAL_CALL, cname, cargs, ptr::null_mut(), &mut err),
        }
    };
    if err.is_err() {
        return None;
    }
    Some(obj)
}

pub fn call_fn_as<V: FromObject>(name: &str, args: &Array) -> Option<V> {
    let obj = call_function(name, args)?;
    V::from_object(obj).ok()
}

pub(crate) fn call_string(name: &str, args: &Array) -> Option<String> {
    let value = call_fn_as::<nvim_oxi::String>(name, args)?;
    // SAFETY: _call_function copies the result with vim_to_object(..., false).
    Some(unsafe { copy_result(value) })
}

pub(crate) fn has_syntax() -> bool {
    thread_local! {
        static ARGS: Array = Array::from_iter([literal(c"syntax_items")]);
    }
    ARGS.with(|args| call_fn_as::<i64>("has", args).unwrap_or(0) != 0)
}

pub(crate) fn state_busy() -> bool {
    thread_local! {
        static ARGS: Array = Array::from_iter([literal(c"a")]);
    }
    ARGS.with(|args| call_string("state", args).is_some_and(|s| !s.is_empty()))
}

/// `call_function(name, [])`
pub fn call_fn0_as<V: FromObject>(name: &str) -> Option<V> {
    call_fn_as(name, &Array::new())
}

/// Read the full mode directly, including operator-pending suffixes.
pub fn get_mode_full() -> Option<String> {
    // SAFETY: the null arena gives us an owned dictionary. Its keys are
    // static, but the mode string is allocated by arena_alloc(NULL, ...).
    let dict = unsafe { nvim_get_mode(ptr::null_mut()) };
    let (_, mode) = dict.into_iter().find(|(k, _)| k.as_bytes() == b"mode")?;
    let value = nvim_oxi::String::try_from(mode).ok()?;
    // SAFETY: nvim_get_mode allocated this value as documented above.
    Some(unsafe { copy_result(value) })
}

/// vimscript `mode()` (the abbreviated form) via native `nvim_get_mode`.
/// `mode()` equals `mode(1)` except it drops the operator-pending force-motion
/// suffix (`nov`/`noV`/`no^V` -> `no`) and the CTRL-O restart-edit suffix
/// (`niI`/`niR`/`niV` -> `n`); every other mode string is identical. Use this
/// where the original called `mode()` with no argument.
pub fn get_mode() -> Option<String> {
    Some(short_mode(&get_mode_full()?).to_owned())
}

pub fn short_mode(mode: &str) -> &str {
    if mode.starts_with("no") {
        "no"
    } else if mode.starts_with("ni") {
        "n"
    } else {
        mode
    }
}

/// Native option read. `buf`/`win` = 0 means global scope.
pub fn get_option_value(name: &str, buf: i32, win: i32) -> Option<Object> {
    get_option_scoped(name, c"", buf, win)
}

/// Native option read with an explicit `scope` ("", "local", "global").
fn get_option_scoped(
    name: &str,
    scope: &'static std::ffi::CStr,
    buf: i32,
    win: i32,
) -> Option<Object> {
    let (_guard, cname) = cstr(name)?;
    // SAFETY: all-zero `KeyDictOption` is valid (is_set = 0); the optional
    // scope/buf/win fields are set below only alongside their is_set bits, and
    // scope is backed by a static literal.
    let mut opts: KeyDictOption = unsafe { std::mem::zeroed() };
    if !scope.to_bytes().is_empty() {
        opts.scope = CStr {
            data: scope.as_ptr(),
            size: scope.to_bytes().len(),
        };
        opts.is_set |= option_bit(OPTIDX_OPTION_SCOPE);
    }
    if buf != 0 {
        opts.buf = buf;
        opts.is_set |= option_bit(OPTIDX_OPTION_BUF);
    }
    if win != 0 {
        opts.win = win;
        opts.is_set |= option_bit(OPTIDX_OPTION_WIN);
    }
    let mut err = CError::new();
    // SAFETY: module contract; `cname`/`opts.scope` are backed by locals that
    // outlive the call, `opts`/`err` are valid pointers, returned Object owns
    // nvim's allocation.
    let obj = unsafe { nvim_get_option_value(cname, &opts, &mut err) };
    if err.is_err() {
        return None;
    }
    Some(obj)
}

pub fn get_option_as<V: FromObject>(name: &str, buf: i32, win: i32) -> Option<V> {
    let obj = get_option_value(name, buf, win)?;
    V::from_object(obj).ok()
}

pub(crate) fn option_string(name: &str, buf: i32, win: i32) -> Option<String> {
    let value = get_option_as::<nvim_oxi::String>(name, buf, win)?;
    // SAFETY: nvim_get_option_value is FUNC_API_RET_ALLOC.
    Some(unsafe { copy_result(value) })
}

/// Window-local option read (`&l:{name}` in vimscript).
pub(crate) fn local_option_string(name: &str, win: i32) -> Option<String> {
    let obj = get_option_scoped(name, c"local", 0, win)?;
    let value = nvim_oxi::String::try_from(obj).ok()?;
    // SAFETY: nvim_get_option_value is FUNC_API_RET_ALLOC for all scopes.
    Some(unsafe { copy_result(value) })
}

/// Native window-local option set - the equivalent of
/// `setwinvar(win, '&{name}', value)` (`nvim_set_option_value` with `{win}`).
/// Hand-rolled because oxi 0.6's binding targets nvim v0.10 (missing the `arena`
/// param and the `Object` return) and is ABI-broken on 0.13.
pub fn set_option_local(name: &str, win: i32, value: &str) -> bool {
    set_option_string(name, 0, win, value)
}

pub(crate) fn set_option_string(name: &str, buf: i32, win: i32, value: &str) -> bool {
    let (_ng, cname) = match cstr(name) {
        Some(x) => x,
        None => return false,
    };
    let Ok(storage) = CString::new(value) else {
        return false;
    };
    // SAFETY: storage holds value.len() bytes plus the terminating NUL.
    // Neovim copies this option synchronously, leaving storage with Rust.
    let value = unsafe { nvim_oxi::String::from_raw_parts(storage.as_ptr(), value.len()) };
    // SAFETY: all-zero `KeyDictOption` is valid (is_set = 0); `win` is set with
    // its is_set bit. Rest per the module contract.
    let mut opts: KeyDictOption = unsafe { std::mem::zeroed() };
    if buf != 0 {
        opts.buf = buf;
        opts.is_set |= option_bit(OPTIDX_OPTION_BUF);
    }
    if win != 0 {
        opts.win = win;
        opts.is_set |= option_bit(OPTIDX_OPTION_WIN);
    }
    let mut err = CError::new();
    // SAFETY: _ng and storage back the arguments for the whole call. The
    // version-specific signatures and channel follow the module contract.
    unsafe {
        if let Some(v) = LEGACY.get() {
            (v.set)(
                LUA_INTERNAL_CALL,
                cname,
                Object::from(value),
                &opts,
                &mut err,
            );
        } else {
            // Since 0.13 the setter allocates both a temporary command-line
            // string and a structured result. Release them together, including
            // on errors. Avoid allocating entire blocks on hosts without the
            // arena cleanup symbol.
            let mut arena = ApiArena::default();
            let scratch = if cleanup().free_blocks.is_some() {
                &mut arena
            } else {
                ptr::null_mut()
            };
            let result = nvim_set_option_value(
                LUA_INTERNAL_CALL,
                cname,
                Object::from(value),
                &opts,
                scratch,
                &mut err,
            );
            if !scratch.is_null() {
                // The result belongs to the arena, including any nested items.
                std::mem::forget(result);
            }
        }
    }
    !err.is_err()
}

/// Neovim's ARENA_EMPTY. Unlike arena_alloc, dict_get_value requires a
/// non-null arena even for scalar values that never allocate a block.
#[repr(C)]
#[derive(Default)]
struct ApiArena {
    cur_blk: *mut c_void,
    pos: usize,
    size: usize,
}

impl Drop for ApiArena {
    fn drop(&mut self) {
        if !self.cur_blk.is_null() {
            if let Some(free) = cleanup().free_blocks {
                // SAFETY: arena_finish returns exactly cur_blk and resets
                // the arena. This arena is already being dropped, and no
                // references to its contents escape the API wrappers.
                unsafe { free(self.cur_blk) };
            }
        }
    }
}

pub(crate) enum Scope {
    Global,
    Vim,
    Buffer(i32),
}

impl Scope {
    fn read<T>(self, name: &str, convert: impl FnOnce(&Object) -> Option<T>) -> Option<T> {
        let (_guard, name) = cstr(name)?;
        let mut err = CError::new();
        let mut arena = ApiArena::default();
        // SAFETY: all inputs live across the call. Strings may be borrowed
        // from the dictionary and containers belong to the arena. Suppress
        // oxi's recursive Drop even for unexpected list or dict values.
        let value = std::mem::ManuallyDrop::new(unsafe {
            match self {
                Self::Global => nvim_get_var(name, &mut arena, &mut err),
                Self::Vim => nvim_get_vvar(name, &mut arena, &mut err),
                Self::Buffer(buf) => nvim_buf_get_var(buf, name, &mut arena, &mut err),
            }
        });
        if err.is_err() {
            return None;
        }
        convert(&value)
    }

    pub(crate) fn exists(self, name: &str) -> bool {
        self.read(name, |_| Some(())).is_some()
    }

    pub(crate) fn number(self, name: &str) -> Option<i64> {
        self.read(name, |v| match v.kind() {
            // SAFETY: the object tag selects the corresponding union field.
            ObjectKind::Integer => Some(unsafe { v.as_integer_unchecked() }),
            ObjectKind::Boolean => Some(unsafe { v.as_boolean_unchecked() }.into()),
            _ => None,
        })
    }

    pub(crate) fn text(self, name: &str) -> Option<String> {
        self.read(name, |v| {
            (v.kind() == ObjectKind::String).then(|| {
                // SAFETY: the tag was checked. Copy the string before any
                // further Neovim call can invalidate dictionary storage.
                unsafe { v.as_nvim_str_unchecked() }
                    .to_string_lossy()
                    .into_owned()
            })
        })
    }
}
