//! Module "netlog" — read-only network observation. Logs every Addressables
//! UnityWebRequest URL (the `ResourceManager.WebRequestOverride` hook the game
//! already calls right before `SendWebRequest`) and every message the game routes
//! through `Logger.onHandleLogEvent` (where its `Debug.LogError` goes; that build
//! never writes those to Player.log). No detours; request contents are untouched.
//!
//! The watcher thread polls with raw memory reads and is attached to IL2CPP only
//! while it joins a delegate. libil2cpp's shutdown joins every attached
//! non-background thread, so a watcher that stayed attached would keep the game
//! process alive after its window closed.
use crate::module::{LoaderCtx, Module};

pub struct Netlog;

impl Module for Netlog {
    fn name(&self) -> &str {
        "netlog"
    }

    #[cfg(windows)]
    fn init(&self, ctx: &LoaderCtx) -> anyhow::Result<()> {
        imp::start(ctx.il2cpp)
    }

    #[cfg(not(windows))]
    fn init(&self, _ctx: &LoaderCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use crate::il2cpp::Il2Cpp;
    use crate::logging;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::sync::OnceLock;
    use std::time::Duration;

    // System.Delegate (verified in this build's dump): method_ptr@0x10,
    // invoke_impl@0x18, extra_arg@0x38. A delegate is invoked as
    // `invoke_impl(method_code, args.., method)`; Delegate.Combine clones the first
    // operand and sets the clone's invoke_impl from extra_arg, so extra_arg must hold
    // the multicast invoker for the delegate's type.
    const DELEGATE_METHOD_PTR: u32 = 0x10;
    const DELEGATE_INVOKE_IMPL: u32 = 0x18;
    const DELEGATE_EXTRA_ARG: u32 = 0x38;

    const POLL: Duration = Duration::from_millis(250);

    static IL2CPP: OnceLock<&'static Il2Cpp> = OnceLock::new();
    /// The combined WebRequestOverride we last installed; anything else in the
    /// property means the game replaced it and ours must be added again.
    static INSTALLED_OVERRIDE: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

    struct Targets {
        addressables: *mut c_void,
        /// `Addressables.m_AddressablesInstance` (static `AddressablesImpl`).
        addressables_instance: *mut c_void,
        /// Instance offsets of `AddressablesImpl.m_ResourceManager` and of
        /// `ResourceManager.WebRequestOverride`'s backing field.
        impl_resource_manager: u32,
        override_backing: u32,
        set_override: *mut c_void,
        logger: *mut c_void,
        log_event: *mut c_void,
        add_log_event: *mut c_void,
        combine: *mut c_void,
        get_url: *mut c_void,
    }

    // Raw IL2CPP metadata pointers, valid for the process lifetime.
    unsafe impl Send for Targets {}

    pub fn start(il2cpp: &'static Il2Cpp) -> anyhow::Result<()> {
        let _ = IL2CPP.set(il2cpp);
        let targets = resolve(il2cpp)?;
        std::thread::Builder::new()
            .name("clientpatch-netlog".into())
            .spawn(move || crate::hook::no_panic_void(|| watch(il2cpp, &targets)))?;
        Ok(())
    }

    fn resolve(il2cpp: &Il2Cpp) -> anyhow::Result<Targets> {
        let addressables = il2cpp.class("Unity.Addressables", "UnityEngine.AddressableAssets", "Addressables");
        let addressables_impl =
            il2cpp.class("Unity.Addressables", "UnityEngine.AddressableAssets", "AddressablesImpl");
        let resource_manager = il2cpp.class("Unity.ResourceManager", "UnityEngine.ResourceManagement", "ResourceManager");
        let logger = il2cpp.class("Logger", "", "Logger");
        let request = il2cpp.class("UnityEngine.UnityWebRequestModule", "UnityEngine.Networking", "UnityWebRequest");
        let delegate = il2cpp.class_corlib("System", "Delegate");
        let get_url = {
            let m = il2cpp.method(request, "GetUrl", 0);
            if m.is_null() { il2cpp.method(request, "get_url", 0) } else { m }
        };
        let impl_resource_manager = il2cpp.field(addressables_impl, "m_ResourceManager");
        let override_backing = il2cpp.field(resource_manager, "<WebRequestOverride>k__BackingField");
        let targets = Targets {
            addressables,
            addressables_instance: il2cpp.field(addressables, "m_AddressablesInstance"),
            impl_resource_manager: il2cpp.field_offset(impl_resource_manager),
            override_backing: il2cpp.field_offset(override_backing),
            set_override: il2cpp.method(resource_manager, "set_WebRequestOverride", 1),
            logger,
            log_event: il2cpp.field(logger, "onHandleLogEvent"),
            add_log_event: il2cpp.method(logger, "add_onHandleLogEvent", 1),
            combine: il2cpp.method(delegate, "Combine", 2),
            get_url,
        };
        for (name, p) in [
            ("Addressables", targets.addressables),
            ("Addressables.m_AddressablesInstance", targets.addressables_instance),
            ("AddressablesImpl.m_ResourceManager", impl_resource_manager),
            ("ResourceManager.<WebRequestOverride>k__BackingField", override_backing),
            ("ResourceManager.set_WebRequestOverride", targets.set_override),
            ("Logger", targets.logger),
            ("Logger.onHandleLogEvent", targets.log_event),
            ("Logger.add_onHandleLogEvent", targets.add_log_event),
            ("Delegate.Combine(Delegate, Delegate)", targets.combine),
            ("UnityWebRequest.GetUrl/get_url", targets.get_url),
        ] {
            anyhow::ensure!(!p.is_null(), "{name} not found");
        }
        GET_URL.store(targets.get_url, Ordering::SeqCst);
        Ok(targets)
    }

    static GET_URL: AtomicPtr<c_void> = AtomicPtr::new(core::ptr::null_mut());

    /// Attach both observers once the game has created the delegates they join,
    /// and re-attach the request observer whenever the game replaces the property.
    /// Polling only reads memory; the thread attaches to IL2CPP just for the calls
    /// that join a delegate.
    fn watch(il2cpp: &Il2Cpp, t: &Targets) {
        let mut log_attached = false;
        loop {
            if !log_attached
                && class_initialized(t.logger)
                && !il2cpp.static_peek_ptr(t.logger, t.log_event).is_null()
            {
                log_attached = attached(il2cpp, || attach_log(il2cpp, t));
            }
            let (_, current) = override_slot(il2cpp, t);
            if !current.is_null() && current != INSTALLED_OVERRIDE.load(Ordering::SeqCst) {
                attached(il2cpp, || attach_request(il2cpp, t));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Run `f` with this thread attached to IL2CPP, then detach it again.
    fn attached<R>(il2cpp: &Il2Cpp, f: impl FnOnce() -> R) -> R {
        il2cpp.thread_attach();
        let result = f();
        il2cpp.thread_detach();
        result
    }

    /// `(ResourceManager, WebRequestOverride)` read straight from memory, without
    /// attaching; null until Addressables has initialized. A detached thread is
    /// invisible to the GC, so values read before attaching only signal a change.
    fn override_slot(il2cpp: &Il2Cpp, t: &Targets) -> (*mut c_void, *mut c_void) {
        if !class_initialized(t.addressables) {
            return (core::ptr::null_mut(), core::ptr::null_mut());
        }
        let instance = il2cpp.static_peek_ptr(t.addressables, t.addressables_instance);
        let manager = il2cpp.read_ptr_field(instance, t.impl_resource_manager);
        (manager, il2cpp.read_ptr_field(manager, t.override_backing))
    }

    /// Il2CppClass `cctor_finished_or_no_cctor` (offset 228 in this build; every
    /// `il2cpp_runtime_class_init` guard in GameAssembly tests this word). Touching
    /// statics only after it is set keeps this thread from running a cctor.
    fn class_initialized(class: *mut c_void) -> bool {
        const CCTOR_FINISHED: usize = 228;
        !class.is_null() && unsafe { *((class as *const u8).add(CCTOR_FINISHED) as *const u32) != 0 }
    }

    /// A delegate of `template`'s exact class whose invoke target is `callback`.
    /// `None` if the template carries no multicast invoker (combining would then
    /// leave the result with a null invoke_impl).
    fn delegate_like(il2cpp: &Il2Cpp, template: *mut c_void, callback: *mut c_void) -> Option<*mut c_void> {
        let multicast_invoker = il2cpp.read_ptr_field(template, DELEGATE_EXTRA_ARG);
        if multicast_invoker.is_null() {
            return None;
        }
        let ours = il2cpp.object_new(il2cpp.object_class(template));
        if ours.is_null() {
            return None;
        }
        il2cpp.write_ptr_field(ours, DELEGATE_METHOD_PTR, callback);
        il2cpp.write_ptr_field(ours, DELEGATE_INVOKE_IMPL, callback);
        il2cpp.write_ptr_field(ours, DELEGATE_EXTRA_ARG, multicast_invoker);
        il2cpp.gc_root(ours);
        Some(ours)
    }

    fn attach_log(il2cpp: &Il2Cpp, t: &Targets) -> bool {
        let current = il2cpp.static_get_ptr(t.log_event);
        if current.is_null() {
            return false; // no game subscriber yet; nothing to copy the invoker from
        }
        let Some(ours) = delegate_like(il2cpp, current, on_log as *mut c_void) else {
            logging::line("ERR", "netlog: Logger.onHandleLogEvent has no multicast invoker; log observer not attached");
            return true;
        };
        if il2cpp.invoke_ok(t.add_log_event, core::ptr::null_mut(), &mut [ours]).is_some() {
            logging::line("INFO", "netlog: observing Logger.onHandleLogEvent");
        }
        true
    }

    /// Runs attached. Reads the property again: the GC now scans this thread's
    /// stack, so the delegate cannot be collected while it is combined.
    fn attach_request(il2cpp: &Il2Cpp, t: &Targets) {
        let (manager, current) = override_slot(il2cpp, t);
        if current.is_null() || current == INSTALLED_OVERRIDE.load(Ordering::SeqCst) {
            return; // the game has not set its override yet, or ours is still in place
        }
        let Some(ours) = delegate_like(il2cpp, current, on_request as *mut c_void) else {
            logging::line("ERR", "netlog: WebRequestOverride has no multicast invoker; request observer not attached");
            INSTALLED_OVERRIDE.store(current, Ordering::SeqCst);
            return;
        };
        let Some(combined) = il2cpp.invoke_ok(t.combine, core::ptr::null_mut(), &mut [current, ours]) else {
            return;
        };
        il2cpp.gc_root(combined);
        if il2cpp.invoke_ok(t.set_override, manager, &mut [combined]).is_some() {
            INSTALLED_OVERRIDE.store(combined, Ordering::SeqCst);
            logging::line("INFO", "netlog: observing ResourceManager.WebRequestOverride");
        }
    }

    /// `Action<UnityWebRequest>` target: `invoke_impl(method_code, request, method)`.
    unsafe extern "C" fn on_request(_code: *mut c_void, request: *mut c_void, _method: *mut c_void) {
        crate::hook::no_panic_void(|| {
            let (Some(il2cpp), get_url) = (IL2CPP.get(), GET_URL.load(Ordering::SeqCst)) else {
                return;
            };
            if request.is_null() {
                return;
            }
            let url = il2cpp.invoke(get_url, request, &mut []);
            logging::line("NET", &il2cpp.string_to_rust(url));
        });
    }

    /// `Action<string, string, LogType>` target:
    /// `invoke_impl(method_code, condition, stackTrace, type, method)`.
    unsafe extern "C" fn on_log(
        _code: *mut c_void,
        condition: *mut c_void,
        _stack_trace: *mut c_void,
        log_type: i32,
        _method: *mut c_void,
    ) {
        crate::hook::no_panic_void(|| {
            let Some(il2cpp) = IL2CPP.get() else {
                return;
            };
            // UnityEngine.LogType: Error=0, Assert=1, Warning=2, Log=3, Exception=4.
            let kind = match log_type {
                0 => "error",
                1 => "assert",
                2 => "warning",
                3 => "log",
                4 => "exception",
                _ => "?",
            };
            logging::line("GLOG", &format!("{kind}: {}", il2cpp.string_to_rust(condition)));
        });
    }
}
