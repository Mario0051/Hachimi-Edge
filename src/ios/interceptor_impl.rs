use crate::core::{interceptor::HookHandle, Error};
use once_cell::sync::OnceCell;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type MsHookFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void);

enum HookBackend {
    Aot,
    Substrate { hook_fn: MsHookFn },
    Dobby,
}

static BACKEND: OnceCell<HookBackend> = OnceCell::new();
static AOT_TEXT_CAVES: OnceCell<Vec<(usize, usize)>> = OnceCell::new();
static AOT_DATA_CAVES: OnceCell<Vec<(usize, usize)>> = OnceCell::new();
static AOT_AVAILABLE: AtomicBool = AtomicBool::new(false);

pub fn is_aot_available() -> bool {
    AOT_AVAILABLE.load(Ordering::Acquire)
}

fn get_os_major_version() -> i32 {
    unsafe {
        let mut os_version = [0u8; 32];
        let mut size = std::mem::size_of_val(&os_version);
        if libc::sysctlbyname(
            b"kern.osproductversion\0".as_ptr() as *const _,
            os_version.as_mut_ptr() as *mut _,
            &mut size,
            std::ptr::null_mut(),
            0,
        ) == 0 {
            let version_str = std::ffi::CStr::from_ptr(os_version.as_ptr() as *const _).to_string_lossy();
            if let Some(major_str) = version_str.split('.').next() {
                return major_str.parse().unwrap_or(0);
            }
        }
        0
    }
}

fn is_macos_hardware() -> bool {
    type ObjcGetClassFn = unsafe extern "C" fn(*const u8) -> *mut c_void;
    type SelRegisterNameFn = unsafe extern "C" fn(*const u8) -> *mut c_void;
    type ObjcMsgSendFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type ObjcMsgSendBoolFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool;
    type ClassRespondsToSelectorFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool;
    type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;

    unsafe {
        let objc = libc::dlopen(b"/usr/lib/libobjc.A.dylib\0".as_ptr() as *const _, libc::RTLD_LAZY);
        if objc.is_null() {
            return false;
        }

        let mut is_mac = false;

        let sym_get_class = libc::dlsym(objc, b"objc_getClass\0".as_ptr() as *const _);
        let sym_sel_reg = libc::dlsym(objc, b"sel_registerName\0".as_ptr() as *const _);
        let sym_msg_send = libc::dlsym(objc, b"objc_msgSend\0".as_ptr() as *const _);
        let sym_responds = libc::dlsym(objc, b"class_respondsToSelector\0".as_ptr() as *const _);
        let sym_obj_class = libc::dlsym(objc, b"object_getClass\0".as_ptr() as *const _);

        if !sym_get_class.is_null() && !sym_sel_reg.is_null() && !sym_msg_send.is_null()
            && !sym_responds.is_null() && !sym_obj_class.is_null()
        {
            let objc_get_class: ObjcGetClassFn = std::mem::transmute(sym_get_class);
            let sel_register_name: SelRegisterNameFn = std::mem::transmute(sym_sel_reg);
            let objc_msg_send: ObjcMsgSendFn = std::mem::transmute(sym_msg_send);
            let objc_msg_send_bool: ObjcMsgSendBoolFn = std::mem::transmute(sym_msg_send);
            let class_responds_to_selector: ClassRespondsToSelectorFn = std::mem::transmute(sym_responds);
            let object_get_class: ObjectGetClassFn = std::mem::transmute(sym_obj_class);

            let cls = objc_get_class(b"NSProcessInfo\0".as_ptr());
            if !cls.is_null() {
                let sel_process_info = sel_register_name(b"processInfo\0".as_ptr());
                let process_info = objc_msg_send(cls, sel_process_info);

                if !process_info.is_null() {
                    let sel_is_mac = sel_register_name(b"isiOSAppOnMac\0".as_ptr());
                    let obj_cls = object_get_class(process_info);

                    if class_responds_to_selector(obj_cls, sel_is_mac) {
                        is_mac = objc_msg_send_bool(process_info, sel_is_mac);
                    }
                }
            }
        }

        libc::dlclose(objc);
        is_mac
    }
}

unsafe fn find_substrate_hook_fn() -> Option<MsHookFn> {
    const RTLD_DEFAULT: *mut c_void = std::ptr::null_mut::<c_void>().wrapping_sub(2) as *mut c_void;
    const HOOK_SYM: &[u8] = b"MSHookFunction\0";

    let sym = libc::dlsym(RTLD_DEFAULT, HOOK_SYM.as_ptr() as *const _);
    if !sym.is_null() {
        return Some(std::mem::transmute(sym));
    }

    const PATHS: &[&[u8]] = &[
        b"/var/jb/usr/lib/libellekit.dylib\0",
        b"/usr/lib/libsubstrate.dylib\0",
        b"/usr/lib/libhooker.dylib\0",
    ];
    for &path in PATHS {
        let handle = libc::dlopen(path.as_ptr() as *const _, libc::RTLD_LAZY | libc::RTLD_GLOBAL);
        if handle.is_null() { continue; }
        let sym = libc::dlsym(handle, HOOK_SYM.as_ptr() as *const _);
        if !sym.is_null() {
            return Some(std::mem::transmute(sym));
        }
        libc::dlclose(handle);
    }

    None
}

fn backend() -> &'static HookBackend {
    BACKEND.get_or_init(|| {
        if is_aot_available() {
            info!("iOS: using AOT hook backend");
            return HookBackend::Aot;
        }

        unsafe {
            let is_mac = is_macos_hardware();
            let major_version = get_os_major_version();

            if !is_mac && major_version >= 26 {
                info!("iOS: using Dobby for hooking");
                return HookBackend::Dobby;
            }

            if let Some(hook_fn) = find_substrate_hook_fn() {
                info!("iOS: using Substrate/Ellekit for hooking");
                return HookBackend::Substrate { hook_fn };
            }

            info!("iOS: falling back to Dobby for hooking");
            HookBackend::Dobby
        }
    })
}

fn is_in_caves(addr: usize, len: usize, caves: &[(usize, usize)]) -> bool {
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    caves.iter().any(|&(start, stop)| addr >= start && end <= stop)
}

#[inline]
unsafe fn decode_aot_dispatcher(disp_addr: usize) -> Option<usize> {
    let w0 = *(disp_addr as *const u32);
    let w1 = *((disp_addr + 4) as *const u32);
    let w2 = *((disp_addr + 8) as *const u32);
    let w3 = *((disp_addr + 12) as *const u32);

    let is_adrp_x16 = (w0 & 0x9F00_001F) == 0x9000_0010;
    let is_add_x16 = (w1 & 0xFFC0_03FF) == 0x9100_0210;
    let is_ldr_x16 = w2 == 0xF940_0210;
    let is_br_x16 = w3 == 0xD61F_0200;
    if !is_adrp_x16 || !is_add_x16 || !is_ldr_x16 || !is_br_x16 {
        return None;
    }

    let immlo = ((w0 >> 29) & 0x3) as i64;
    let immhi = ((w0 >> 5) & 0x7_FFFF) as i64;
    let mut imm = (immhi << 2) | immlo;
    if (imm & 0x10_0000) != 0 {
        imm -= 0x20_0000;
    }
    let page = ((disp_addr as i64) & !0xFFF).wrapping_add(imm << 12);
    let off12 = ((w1 >> 10) & 0xFFF) as i64;
    Some(page.wrapping_add(off12) as usize)
}

pub unsafe fn init_aot_table(base_addr: usize) {
    if AOT_AVAILABLE.load(Ordering::Acquire) {
        return;
    }

    let header = base_addr as *const u8;
    let magic = u32::from_le_bytes(*(header as *const [u8; 4]));
    if magic != 0xfeedfacf {
        return;
    }

    let ncmds = u32::from_le_bytes(*(header.add(16) as *const [u8; 4]));
    let sizeofcmds = u32::from_le_bytes(*(header.add(20) as *const [u8; 4])) as usize;
    let header_end_off = 32usize + sizeofcmds;

    let mut text_vmaddr = 0usize;
    let mut text_vmsize = 0usize;
    let mut text_filesize = 0usize;
    let mut text_sections: Vec<(usize, usize)> = Vec::new();
    let mut found_text = false;

    let mut data_vmaddr = 0usize;
    let mut data_vmsize = 0usize;
    let mut data_sections: Vec<(usize, usize)> = Vec::new();
    let mut found_data = false;

    let mut offset = 32usize;
    for _ in 0..ncmds {
        if offset + 8 > header_end_off { break; }
        let cmd = u32::from_le_bytes(*(header.add(offset) as *const [u8; 4]));
        let cmdsize = u32::from_le_bytes(*(header.add(offset + 4) as *const [u8; 4])) as usize;
        if cmdsize < 8 || offset + cmdsize > header_end_off { break; }

        if cmd == 0x19 && cmdsize >= 72 {
            let segname = std::slice::from_raw_parts(header.add(offset + 8), 16);
            let vmaddr = u64::from_le_bytes(*(header.add(offset + 24) as *const [u8; 8])) as usize;
            let vmsize = u64::from_le_bytes(*(header.add(offset + 32) as *const [u8; 8])) as usize;
            let filesize = u64::from_le_bytes(*(header.add(offset + 48) as *const [u8; 8])) as usize;
            let nsects = u32::from_le_bytes(*(header.add(offset + 64) as *const [u8; 4])) as usize;
            if 72 + nsects.saturating_mul(80) > cmdsize {
                offset += cmdsize;
                continue;
            }

            let is_text = segname.starts_with(b"__TEXT\0");
            let is_data = segname.starts_with(b"__DATA\0");
            if is_text || is_data {
                let mut secs = Vec::with_capacity(nsects);
                let mut sec_off = offset + 72;
                for _ in 0..nsects {
                    let s_addr = u64::from_le_bytes(*(header.add(sec_off + 32) as *const [u8; 8])) as usize;
                    let s_size = u64::from_le_bytes(*(header.add(sec_off + 40) as *const [u8; 8])) as usize;
                    if s_size > 0 {
                        secs.push((s_addr, s_size));
                    }
                    sec_off += 80;
                }
                if is_text {
                    found_text = true;
                    text_vmaddr = vmaddr;
                    text_vmsize = vmsize;
                    text_filesize = filesize;
                    text_sections = secs;
                } else {
                    found_data = true;
                    data_vmaddr = vmaddr;
                    data_vmsize = vmsize;
                    data_sections = secs;
                }
            }
        }
        offset += cmdsize;
    }

    if !found_text || !found_data {
        return;
    }

    let slide = base_addr.wrapping_sub(text_vmaddr);

    text_sections.sort_unstable_by_key(|&(addr, _)| addr);
    let header_end_va = text_vmaddr.saturating_add(header_end_off);
    let text_mapped_end_va = text_vmaddr.saturating_add(text_filesize.min(text_vmsize));

    let mut text_caves: Vec<(usize, usize)> = Vec::new();
    let mut cursor = header_end_va;
    for &(s_addr, s_size) in &text_sections {
        if s_addr > cursor {
            let gap_start = (cursor + 3) & !3;
            let gap_end = s_addr.min(text_mapped_end_va) & !3;
            if gap_end >= gap_start.saturating_add(24) {
                text_caves.push((slide.wrapping_add(gap_start), slide.wrapping_add(gap_end)));
            }
        }
        cursor = cursor.max(s_addr.saturating_add(s_size));
    }

    let text_last_end = text_sections
        .iter()
        .map(|&(a, s)| a.saturating_add(s))
        .max()
        .unwrap_or(text_vmaddr);
    let text_tail_start = ((text_last_end + 15) & !15).max(header_end_va);
    if text_mapped_end_va >= text_tail_start.saturating_add(24) {
        text_caves.push((
            slide.wrapping_add(text_tail_start),
            slide.wrapping_add(text_mapped_end_va),
        ));
    }

    data_sections.sort_unstable_by_key(|&(addr, _)| addr);
    let mut data_caves: Vec<(usize, usize)> = Vec::new();
    let data_last_end = data_sections
        .iter()
        .map(|&(a, s)| a.saturating_add(s))
        .max()
        .unwrap_or(data_vmaddr);
    let data_tail_start = (data_last_end + 15) & !15;
    let data_seg_end = data_vmaddr.saturating_add(data_vmsize);
    if data_seg_end >= data_tail_start.saturating_add(16) {
        data_caves.push((
            slide.wrapping_add(data_tail_start),
            slide.wrapping_add(data_seg_end),
        ));
    }

    let mut data_cursor = data_vmaddr;
    for &(s_addr, s_size) in &data_sections {
        let gap_start = (data_cursor + 15) & !15;
        let gap_end = s_addr & !15;
        if gap_end >= gap_start.saturating_add(16) {
            data_caves.push((slide.wrapping_add(gap_start), slide.wrapping_add(gap_end)));
        }
        data_cursor = data_cursor.max(s_addr.saturating_add(s_size));
    }

    if text_caves.is_empty() || data_caves.is_empty() {
        return;
    }

    let mut hook_count = 0usize;
    for &(cave_start, cave_end) in &text_caves {
        let mut p = (cave_start + 3) & !3;
        while p + 24 <= cave_end {
            if let Some(data_addr) = decode_aot_dispatcher(p) {
                if (data_addr & 7) == 0 && is_in_caves(data_addr, 16, &data_caves) {
                    let tramp_addr = p + 16;
                    let slot = data_addr as *mut usize;

                    *slot = tramp_addr;
                    *(slot.add(1)) = tramp_addr;

                    hook_count += 1;
                    p += 24;
                    continue;
                }
            }
            p += 4;
        }
    }

    if hook_count == 0 {
        debug!("iOS: no AOT dispatcher stubs found in __TEXT caves; AOT disabled.");
        return;
    }

    info!(
        "iOS AOT Table: initialized {} hooks across {} __TEXT cave(s) and {} __DATA cave(s)",
        hook_count,
        text_caves.len(),
        data_caves.len()
    );

    let _ = AOT_TEXT_CAVES.set(text_caves);
    let _ = AOT_DATA_CAVES.set(data_caves);
    AOT_AVAILABLE.store(true, Ordering::Release);
}

unsafe fn resolve_aot_slot(orig_addr: usize) -> Option<(*mut usize, *const usize)> {
    if orig_addr == 0 || (orig_addr & 3) != 0 {
        return None;
    }

    let text_caves = AOT_TEXT_CAVES.get()?;
    let data_caves = AOT_DATA_CAVES.get()?;

    let mut cursor = orig_addr;
    for _ in 0..3 {
        if is_in_caves(cursor, 24, text_caves) {
            if let Some(data_addr) = decode_aot_dispatcher(cursor) {
                if (data_addr & 7) == 0 && is_in_caves(data_addr, 16, data_caves) {
                    return Some((data_addr as *mut usize, (data_addr + 8) as *const usize));
                }
            }
        }

        let insn = *(cursor as *const u32);
        if (insn & 0xFC00_0000) == 0x1400_0000 {
            let mut offset = (insn & 0x03FF_FFFF) as i32;
            if (offset & 0x0200_0000) != 0 {
                offset |= -0x0400_0000;
            }
            cursor = (cursor as i64 + (offset as i64 * 4)) as usize;
        } else {
            break;
        }
    }

    None
}

unsafe fn hook_aot(orig_addr: usize, hook_addr: usize) -> Result<usize, Error> {
    let (hook_ptr, tramp_ptr) = resolve_aot_slot(orig_addr)
        .ok_or_else(|| Error::HookingError(format!("Function at {:#x} was not AOT patched", orig_addr)))?;

    let prev_target = *hook_ptr;
    if prev_target == hook_addr {
        return Ok(*tramp_ptr);
    }
    *hook_ptr = hook_addr;

    info!(
        "iOS AOT Hook successful! Orig: {:#x} -> Hook: {:#x}, Next: {:#x}",
        orig_addr, hook_addr, prev_target
    );
    Ok(prev_target)
}

unsafe fn hook_substrate(hook_fn: MsHookFn, orig_addr: usize, hook_addr: usize) -> Result<usize, Error> {
    let mut trampoline: *mut c_void = std::ptr::null_mut();
    hook_fn(orig_addr as *mut c_void, hook_addr as *mut c_void, &mut trampoline);
    if trampoline.is_null() {
        Err(Error::HookingError("MSHookFunction returned null trampoline".into()))
    } else {
        Ok(trampoline as usize)
    }
}

unsafe fn hook_dobby(orig_addr: usize, hook_addr: usize) -> Result<usize, Error> {
    Ok(dobby_rs::hook(orig_addr as *mut c_void, hook_addr as *mut c_void)? as usize)
}

pub unsafe fn hook(orig_addr: usize, hook_addr: usize) -> Result<usize, Error> {
    match backend() {
        HookBackend::Aot => {
            match hook_aot(orig_addr, hook_addr) {
                Ok(tramp) => Ok(tramp),
                Err(aot_err) => {
                    warn!("AOT hook failed ({}); attempting dynamic hook fallback...", aot_err);
                    if let Some(hook_fn) = find_substrate_hook_fn() {
                        hook_substrate(hook_fn, orig_addr, hook_addr)
                    } else {
                        hook_dobby(orig_addr, hook_addr)
                    }
                }
            }
        }
        HookBackend::Substrate { hook_fn } => {
            hook_substrate(*hook_fn, orig_addr, hook_addr)
        }
        HookBackend::Dobby => {
            hook_dobby(orig_addr, hook_addr)
        }
    }
}

unsafe fn unhook_aot(hook: &HookHandle) -> Result<(), Error> {
    if let Some((hook_ptr, tramp_ptr)) = resolve_aot_slot(hook.orig_addr) {
        *hook_ptr = *tramp_ptr;
        info!("iOS AOT Unhook successful! Orig: {:#x}", hook.orig_addr);
        return Ok(());
    }

    let _ = dobby_rs::unhook(hook.orig_addr as *mut c_void);
    Ok(())
}

pub unsafe fn unhook(hook: &HookHandle) -> Result<(), Error> {
    match backend() {
        HookBackend::Aot => {
            unhook_aot(hook)
        }
        HookBackend::Substrate { .. } => {
            Ok(())
        }
        HookBackend::Dobby => {
            dobby_rs::unhook(hook.orig_addr as *mut c_void)?;
            Ok(())
        }
    }
}

impl From<dobby_rs::DobbyHookError> for Error {
    fn from(e: dobby_rs::DobbyHookError) -> Self {
        Error::HookingError(e.to_string())
    }
}

pub unsafe fn find_symbol_by_name(module: &str, symbol: &str) -> Result<usize, Error> {
    if let Some(addr) = dobby_rs::resolve_symbol(module, symbol) {
        return Ok(addr as usize);
    }

    if let Ok(sym_c) = std::ffi::CString::new(symbol) {
        let addr = libc::dlsym(libc::RTLD_DEFAULT, sym_c.as_ptr());
        if !addr.is_null() { return Ok(addr as usize); }

        let underscored = format!("_{}", symbol);
        if let Ok(sym_under) = std::ffi::CString::new(underscored) {
            let addr_under = libc::dlsym(libc::RTLD_DEFAULT, sym_under.as_ptr());
            if !addr_under.is_null() { return Ok(addr_under as usize); }
        }
    }

    Err(Error::SymbolNotFound(module.to_owned(), symbol.to_owned()))
}

pub unsafe fn get_vtable_from_instance(_instance_addr: usize) -> *mut usize {
    unimplemented!("vtable hooking not used on iOS")
}

pub unsafe fn hook_vtable(_vtable: *mut usize, _vtable_index: usize, _hook_addr: usize) -> Result<HookHandle, Error> {
    unimplemented!("vtable hooking not used on iOS")
}

pub unsafe fn unhook_vtable(_hook: &HookHandle) -> Result<(), Error> {
    unimplemented!("vtable hooking not used on iOS")
}