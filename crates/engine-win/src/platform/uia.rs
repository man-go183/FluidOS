//! UIA (UI Automation) provider exposing a window's retained element
//! model (window root + Text/Image elements derived from draw
//! commands) to screen readers and automation tools.
//!
//! windows 0.58's Accessibility module has no `_Impl` traits, so this
//! is a hand-written manual-COM implementation: one object with three
//! interface vtables (Simple / Fragment / FragmentRoot) at known
//! offsets, a single refcount, QI by IID comparison. Vtable layouts
//! are taken verbatim from `IRawElementProvider*_Vtbl` in the crate.

use super::{elements_of_hwnd, UiElementKind};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::{
    E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HANDLE, HWND,
    LPARAM, LRESULT, POINT, S_OK, WPARAM,
};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::UI::Accessibility::{
    IRawElementProviderFragment, IRawElementProviderFragmentRoot, IRawElementProviderFragmentRoot_Vtbl,
    IRawElementProviderFragment_Vtbl, IRawElementProviderSimple, IRawElementProviderSimple_Vtbl,
    NavigateDirection, ProviderOptions, UiaHostProviderFromHwnd, UiaRect,
    UiaReturnRawElementProvider, UIA_AutomationIdPropertyId, UIA_ControlTypePropertyId,
    UIA_FrameworkIdPropertyId, UIA_HasKeyboardFocusPropertyId, UIA_IsEnabledPropertyId,
    UIA_IsKeyboardFocusablePropertyId, UIA_IsOffscreenPropertyId, UIA_NamePropertyId,
};
use windows::core::{GUID, HRESULT, Interface as _, IUnknown_Vtbl};

#[repr(C)]
struct RawProvider {
    simple_vtbl: *const IRawElementProviderSimple_Vtbl,
    fragment_vtbl: *const IRawElementProviderFragment_Vtbl,
    fragment_root_vtbl: *const IRawElementProviderFragmentRoot_Vtbl,
    refs: AtomicU32,
    hwnd: usize,
    /// 0 = window root, >0 = index into the window's element list.
    index: usize,
}

fn simple_offset() -> usize {
    std::mem::offset_of!(RawProvider, simple_vtbl)
}
fn fragment_offset() -> usize {
    std::mem::offset_of!(RawProvider, fragment_vtbl)
}
fn root_offset() -> usize {
    std::mem::offset_of!(RawProvider, fragment_root_vtbl)
}

unsafe fn container_from(this: *mut c_void, offset: usize) -> *mut RawProvider {
    unsafe { (this as *mut u8).sub(offset) as *mut RawProvider }
}

fn new_provider(hwnd: usize, index: usize) -> *mut RawProvider {
    Box::into_raw(Box::new(RawProvider {
        simple_vtbl: &SIMPLE_VTBL,
        fragment_vtbl: &FRAGMENT_VTBL,
        fragment_root_vtbl: &FRAGMENT_ROOT_VTBL,
        refs: AtomicU32::new(1),
        hwnd,
        index,
    }))
}

unsafe fn add_ref(container: *mut RawProvider) -> u32 {
    unsafe { (*container).refs.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe fn release(container: *mut RawProvider) -> u32 {
    let remaining = unsafe { (*container).refs.fetch_sub(1, Ordering::SeqCst) - 1 };
    if remaining == 0 {
        unsafe { drop(Box::from_raw(container)) };
    }
    remaining
}

unsafe fn qi_impl(
    container: *mut RawProvider,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    if iid.is_null() {
        return E_POINTER;
    }
    let wanted = unsafe { &*iid };
    let base = container as *mut c_void;
    let result: Option<*mut c_void> = if *wanted == IRawElementProviderSimple::IID
        || *wanted == windows::core::IUnknown::IID
    {
        Some(unsafe { base.add(simple_offset()) })
    } else if *wanted == IRawElementProviderFragment::IID {
        Some(unsafe { base.add(fragment_offset()) })
    } else if *wanted == IRawElementProviderFragmentRoot::IID {
        Some(unsafe { base.add(root_offset()) })
    } else {
        None
    };
    match result {
        Some(ptr) => {
            unsafe { add_ref(container) };
            unsafe { *out = ptr };
            S_OK
        }
        None => E_NOINTERFACE,
    }
}

// QI/AddRef/Release wrappers per interface offset.
unsafe extern "system" fn qi_simple(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe { qi_impl(container_from(this, simple_offset()), iid, out) }
}
unsafe extern "system" fn qi_fragment(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe { qi_impl(container_from(this, fragment_offset()), iid, out) }
}
unsafe extern "system" fn qi_root(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe { qi_impl(container_from(this, root_offset()), iid, out) }
}
unsafe extern "system" fn addref_simple(this: *mut c_void) -> u32 {
    unsafe { add_ref(container_from(this, simple_offset())) }
}
unsafe extern "system" fn addref_fragment(this: *mut c_void) -> u32 {
    unsafe { add_ref(container_from(this, fragment_offset())) }
}
unsafe extern "system" fn addref_root(this: *mut c_void) -> u32 {
    unsafe { add_ref(container_from(this, root_offset())) }
}
unsafe extern "system" fn release_simple(this: *mut c_void) -> u32 {
    unsafe { release(container_from(this, simple_offset())) }
}
unsafe extern "system" fn release_fragment(this: *mut c_void) -> u32 {
    unsafe { release(container_from(this, fragment_offset())) }
}
unsafe extern "system" fn release_root(this: *mut c_void) -> u32 {
    unsafe { release(container_from(this, root_offset())) }
}

fn provider_of(this: *mut c_void, offset: usize) -> *mut RawProvider {
    unsafe { container_from(this, offset) }
}

fn elements_for(provider: &RawProvider) -> Option<Vec<super::UiElement>> {
    let hwnd = HWND(provider.hwnd as *mut c_void);
    elements_of_hwnd(hwnd)
}

fn kind_of(element: &super::UiElement) -> UiElementKind {
    element.kind
}

/// Screen-space bounding rectangle for an element, in physical pixels.
fn screen_rect(hwnd: HWND, element: &super::UiElement) -> UiaRect {
    unsafe {
        let mut origin = POINT { x: 0, y: 0 };
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin);
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 };
        UiaRect {
            left: origin.x as f64 + element.x as f64 * scale,
            top: origin.y as f64 + element.y as f64 * scale,
            width: element.width as f64 * scale,
            height: element.height as f64 * scale,
        }
    }
}

unsafe extern "system" fn provider_options(this: *mut c_void, out: *mut ProviderOptions) -> HRESULT {
    let _ = this;
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = windows::Win32::UI::Accessibility::ProviderOptions_ServerSideProvider };
    S_OK
}

unsafe extern "system" fn get_pattern_provider(
    this: *mut c_void,
    _pattern: windows::Win32::UI::Accessibility::UIA_PATTERN_ID,
    out: *mut *mut c_void,
) -> HRESULT {
    let _ = this;
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    S_OK
}

unsafe extern "system" fn get_property_value(
    this: *mut c_void,
    property: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
    out: *mut std::mem::MaybeUninit<windows::core::VARIANT>,
) -> HRESULT {
    let container = provider_of(this, simple_offset());
    if out.is_null() {
        return E_POINTER;
    }
    let Some(elements) = elements_for(unsafe { &*container }) else {
        return E_FAIL;
    };
    let Some(element) = elements.get(unsafe { (*container).index }) else {
        return E_FAIL;
    };
    let value = if property == UIA_NamePropertyId {
        windows::core::VARIANT::from(element.name.as_str())
    } else if property == UIA_ControlTypePropertyId {
        windows::core::VARIANT::from(kind_of(element).control_type_id())
    } else if property == UIA_IsEnabledPropertyId {
        windows::core::VARIANT::from(true)
    } else if property == UIA_HasKeyboardFocusPropertyId {
        windows::core::VARIANT::from(false)
    } else if property == UIA_IsKeyboardFocusablePropertyId {
        windows::core::VARIANT::from(false)
    } else if property == UIA_IsOffscreenPropertyId {
        windows::core::VARIANT::from(false)
    } else if property == UIA_FrameworkIdPropertyId {
        windows::core::VARIANT::from("FluidOS")
    } else if property == UIA_AutomationIdPropertyId {
        windows::core::VARIANT::from("")
    } else {
        return E_INVALIDARG;
    };
    unsafe { out.write(std::mem::MaybeUninit::new(value)) };
    S_OK
}

unsafe extern "system" fn host_raw_element_provider(
    this: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    let container = provider_of(this, simple_offset());
    if out.is_null() {
        return E_POINTER;
    }
    let hwnd = HWND(unsafe { (*container).hwnd } as *mut c_void);
    match unsafe { UiaHostProviderFromHwnd(hwnd) } {
        Ok(provider) => {
            unsafe { *out = provider.as_raw() };
            std::mem::forget(provider);
            S_OK
        }
        Err(_) => E_FAIL,
    }
}

// --- Fragment ---------------------------------------------------------------

unsafe extern "system" fn navigate(
    this: *mut c_void,
    direction: NavigateDirection,
    out: *mut *mut c_void,
) -> HRESULT {
    let container = provider_of(this, fragment_offset());
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    let hwnd_usize = unsafe { (*container).hwnd };
    let index = unsafe { (*container).index };
    let Some(elements) = elements_for(unsafe { &*container }) else {
        return E_FAIL;
    };
    let count = elements.len();
    let target: Option<usize> = if direction.0 == 0 {
        // Parent: children go to root; root has none here.
        if index > 0 { Some(0) } else { None }
    } else if direction.0 == 1 {
        // NextSibling (root is not a sibling of its children).
        if index >= 1 && index + 1 < count { Some(index + 1) } else { None }
    } else if direction.0 == 2 {
        // PreviousSibling.
        if index > 1 { Some(index - 1) } else { None }
    } else if direction.0 == 3 || direction.0 == 5 {
        // FirstChild / StartOfFile.
        if index == 0 && count > 1 { Some(1) } else { None }
    } else if direction.0 == 4 || direction.0 == 6 {
        // LastChild / EndOfFile.
        if index == 0 && count > 1 { Some(count - 1) } else { None }
    } else {
        None
    };
    if let Some(target_index) = target {
        let created = new_provider(hwnd_usize, target_index);
        unsafe {
            *out = (created as *mut u8).add(fragment_offset()) as *mut c_void;
        }
    }
    S_OK
}

#[link(name = "oleaut32")]
extern "system" {
    fn SafeArrayCreateVector(vt: u16, lbound: u32, celements: u32) -> *mut SAFEARRAY;
    fn SafeArrayAccessData(psa: *mut SAFEARRAY, ppvdata: *mut *mut c_void) -> HRESULT;
    fn SafeArrayUnaccessData(psa: *mut SAFEARRAY) -> HRESULT;
}

unsafe extern "system" fn get_runtime_id(this: *mut c_void, out: *mut *mut SAFEARRAY) -> HRESULT {
    let container = provider_of(this, fragment_offset());
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    let array = unsafe { SafeArrayCreateVector(3, 0, 2) }; // VT_I4
    if array.is_null() {
        return E_OUTOFMEMORY;
    }
    unsafe {
        let mut data: *mut c_void = std::ptr::null_mut();
        if SafeArrayAccessData(array, &mut data).0 < 0 || data.is_null() {
            return E_OUTOFMEMORY;
        }
        let values = data as *mut i32;
        *values = unsafe { (*container).hwnd } as i32;
        *values.add(1) = unsafe { (*container).index } as i32;
        let _ = SafeArrayUnaccessData(array);
        *out = array;
    }
    S_OK
}

unsafe extern "system" fn get_embedded_fragment_roots(
    this: *mut c_void,
    out: *mut *mut SAFEARRAY,
) -> HRESULT {
    let _ = this;
    if out.is_null() {
        return E_POINTER;
    }
    // Empty VT_UNKNOWN vector: no embedded fragment roots.
    let array = unsafe { SafeArrayCreateVector(13, 0, 0) };
    if array.is_null() {
        return E_OUTOFMEMORY;
    }
    unsafe { *out = array };
    S_OK
}

unsafe extern "system" fn bounding_rectangle(this: *mut c_void, out: *mut UiaRect) -> HRESULT {
    let container = provider_of(this, fragment_offset());
    if out.is_null() {
        return E_POINTER;
    }
    let hwnd = HWND(unsafe { (*container).hwnd } as *mut c_void);
    let Some(elements) = elements_for(unsafe { &*container }) else {
        return E_FAIL;
    };
    let Some(element) = elements.get(unsafe { (*container).index }) else {
        return E_FAIL;
    };
    unsafe { *out = screen_rect(hwnd, element) };
    S_OK
}

unsafe extern "system" fn set_focus(this: *mut c_void) -> HRESULT {
    let _ = this;
    E_NOTIMPL
}

unsafe extern "system" fn fragment_root(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    let container = provider_of(this, fragment_offset());
    if out.is_null() {
        return E_POINTER;
    }
    let hwnd_usize = unsafe { (*container).hwnd };
    let index = unsafe { (*container).index };
    let root_container = if index == 0 {
        unsafe { add_ref(container) };
        container
    } else {
        new_provider(hwnd_usize, 0)
    };
    unsafe { *out = (root_container as *mut u8).add(root_offset()) as *mut c_void };
    S_OK
}

// --- FragmentRoot -----------------------------------------------------------

unsafe extern "system" fn element_provider_from_point(
    this: *mut c_void,
    x: f64,
    y: f64,
    out: *mut *mut c_void,
) -> HRESULT {
    let container = provider_of(this, root_offset());
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    let hwnd_usize = unsafe { (*container).hwnd };
    let hwnd = HWND(hwnd_usize as *mut c_void);
    let Some(elements) = elements_for(unsafe { &*container }) else {
        return E_FAIL;
    };
    unsafe {
        let mut point = POINT { x: x as i32, y: y as i32 };
        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point);
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let scale = if dpi == 0 { 1.0f32 } else { dpi as f32 / 96.0 };
        let (px, py) = (point.x as f32 / scale, point.y as f32 / scale);
        // Topmost (last drawn) element containing the point wins.
        let mut found: Option<usize> = None;
        for (i, element) in elements.iter().enumerate().skip(1) {
            if px >= element.x
                && px < element.x + element.width
                && py >= element.y
                && py < element.y + element.height
            {
                found = Some(i);
            }
        }
        let chosen = match found {
            Some(i) => Some(i),
            None => {
                // Fall back to the root when inside the client area.
                let root = &elements[0];
                if px >= 0.0 && py >= 0.0 && px < root.width && py < root.height {
                    Some(0)
                } else {
                    None
                }
            }
        };
        if let Some(i) = chosen {
            let created = this_provider(hwnd_usize, i);
            *out = (created as *mut u8).add(fragment_offset()) as *mut c_void;
        }
    }
    S_OK
}

unsafe extern "system" fn get_focus(this: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    let _ = this;
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = std::ptr::null_mut() };
    S_OK
}

// Rename helper to avoid clashing with the `this` constructor above.
fn this_provider(hwnd: usize, index: usize) -> *mut RawProvider {
    new_provider(hwnd, index)
}

static SIMPLE_VTBL: IRawElementProviderSimple_Vtbl = IRawElementProviderSimple_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: qi_simple,
        AddRef: addref_simple,
        Release: release_simple,
    },
    ProviderOptions: provider_options,
    GetPatternProvider: get_pattern_provider,
    GetPropertyValue: get_property_value,
    HostRawElementProvider: host_raw_element_provider,
};

static FRAGMENT_VTBL: IRawElementProviderFragment_Vtbl = IRawElementProviderFragment_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: qi_fragment,
        AddRef: addref_fragment,
        Release: release_fragment,
    },
    Navigate: navigate,
    GetRuntimeId: get_runtime_id,
    BoundingRectangle: bounding_rectangle,
    GetEmbeddedFragmentRoots: get_embedded_fragment_roots,
    SetFocus: set_focus,
    FragmentRoot: fragment_root,
};

static FRAGMENT_ROOT_VTBL: IRawElementProviderFragmentRoot_Vtbl = IRawElementProviderFragmentRoot_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: qi_root,
        AddRef: addref_root,
        Release: release_root,
    },
    ElementProviderFromPoint: element_provider_from_point,
    GetFocus: get_focus,
};

/// WM_GETOBJECT handler: return our root provider for this window.
pub fn handle_get_object(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if std::env::var("FLUIDOS_UIA").map(|v| v == "0").unwrap_or(false) {
        return unsafe {
            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, 0x003D, wparam, lparam)
        };
    }
    if elements_of_hwnd(hwnd).is_none() {
        return unsafe {
            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, 0x003D, wparam, lparam)
        };
    }
    unsafe {
        let container = new_provider(hwnd.0 as usize, 0);
        let iface_raw = IRawElementProviderSimple::from_raw(container as *mut c_void);
        let owned = std::mem::ManuallyDrop::new(iface_raw);
        let result = UiaReturnRawElementProvider(hwnd, wparam, lparam, &*owned);
        // UiaReturnRawElementProvider AddRefs via QI; drop our initial ref.
        let _ = release(container);
        result
    }
}

// Keep HANDLE import referenced for parity with platform code.
#[allow(dead_code)]
fn _unused(_: HANDLE) {}
