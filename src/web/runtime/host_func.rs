//! Rust host functions callable from guests, with no JS involved.
//!
//! Every guest → host adapter calls one of two `extern "C"` thunks, which the
//! guest receives as funcrefs taken from the host's own function table:
//!
//! - [`cc_host_dispatch`]`(func_id, args_ptr, results_ptr)`: lift the args
//!   tuple from host memory, run the closure, lower the results.
//! - [`cc_host_post_return`]`(func_id)`: once the adapter has copied the
//!   results into the guest, drop them and free the buffers.
//!
//! The thunks find the right store through a thread-local pointer, set
//! for the duration of every host → guest call (see [`enter`]).

use std::any::Any;
use std::cell::Cell;
use std::rc::Rc;

use super::host_abi::{Lift, Lower, LowerCx, cc_host_realloc};
use crate::shared::abi::ValType;
use crate::shared::typed::ValTypes;

/// A type-erased host function. It reads args from `args` and writes
/// results to `results` (both host addresses). The returned value keeps the
/// results' borrowed data alive until post-return.
pub(crate) type HostCall<T> = dyn Fn(&mut T, u32, u32) -> Box<dyn Any>;

/// Lowers an async host function's results once its future completes.
pub(crate) type FinishFn = Box<dyn FnOnce(u32) -> Box<dyn Any>>;

/// A type-erased async host function: lifts its args from `args`, then
/// returns a future that yields a [`FinishFn`].
pub(crate) type HostAsyncCall<T> =
    dyn Fn(&mut T, u32) -> std::pin::Pin<Box<dyn std::future::Future<Output = FinishFn>>>;

pub(crate) enum HostKind<T> {
    Sync(Rc<HostCall<T>>),
    Async(Rc<HostAsyncCall<T>>),
}

pub(crate) struct HostFuncDef<T> {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
    pub kind: HostKind<T>,
}

impl<T: 'static> HostFuncDef<T> {
    pub fn wrap<P, R, F>(f: F) -> Self
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: Fn(&mut T, P) -> R + 'static,
    {
        let call = move |data: &mut T, args: u32, results: u32| -> Box<dyn Any> {
            // SAFETY: the adapter wrote a canonical P tuple at `args`, in a
            // buffer it got from cc_host_realloc(P::ALIGN, P::SIZE).
            let p = unsafe { P::load(args as *const u8) };
            cc_host_realloc(args as i32, P::SIZE as i32, P::ALIGN as i32, 0);
            let r = f(data, p);
            let mut cx = LowerCx::default();
            // SAFETY: the adapter allocated R::SIZE bytes at `results`.
            unsafe { r.store(results as *mut u8, &mut cx) };
            Box::new(Pending {
                _value: Box::new((r, cx)),
                results,
                size: R::SIZE,
                align: R::ALIGN,
            })
        };
        Self {
            params: P::val_types(),
            results: R::val_types(),
            kind: HostKind::Sync(Rc::new(call)),
        }
    }

    /// An async host function. The closure runs synchronously with the
    /// store's data and returns a `'static` future. While the future is
    /// pending, the calling guest's stack is suspended (JSPI) and the
    /// browser's event loop keeps running.
    pub fn wrap_async<P, R, F, Fut>(f: F) -> Self
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: Fn(&mut T, P) -> Fut + 'static,
        Fut: std::future::Future<Output = R> + 'static,
    {
        let call = move |data: &mut T, args: u32| {
            // SAFETY: as in `wrap`.
            let p = unsafe { P::load(args as *const u8) };
            cc_host_realloc(args as i32, P::SIZE as i32, P::ALIGN as i32, 0);
            let fut = f(data, p);
            Box::pin(async move {
                let r = fut.await;
                Box::new(move |results: u32| -> Box<dyn Any> {
                    let mut cx = LowerCx::default();
                    unsafe { r.store(results as *mut u8, &mut cx) };
                    Box::new(Pending {
                        _value: Box::new((r, cx)),
                        results,
                        size: R::SIZE,
                        align: R::ALIGN,
                    })
                }) as FinishFn
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = FinishFn>>>
        };
        Self {
            params: P::val_types(),
            results: R::val_types(),
            kind: HostKind::Async(Rc::new(call)),
        }
    }
}

/// Results waiting for the adapter to copy them out.
struct Pending {
    _value: Box<dyn Any>,
    results: u32,
    size: u32,
    align: u32,
}

impl Drop for Pending {
    fn drop(&mut self) {
        cc_host_realloc(self.results as i32, self.size as i32, self.align as i32, 0);
    }
}

/// Implemented by a store's host-call state.
pub(crate) trait Dispatch {
    fn call(&mut self, id: u32, args: u32, results: u32);
    fn post_return(&mut self, id: u32);
    fn resources(&mut self) -> *mut Resources;
    fn host_dtor(&mut self, id: u32, rep: u32);
    fn start_async(
        &mut self,
        id: u32,
        args: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FinishFn>>>;
    fn push_pending(&mut self, keep: Box<dyn Any>);
}

pub(crate) struct HostState<T> {
    pub data: T,
    pub funcs: Vec<Rc<HostCall<T>>>,
    pub async_funcs: Vec<Rc<HostAsyncCall<T>>>,
    pending: Vec<Box<dyn Any>>,
    pub resources: Resources,
    host_dtors: Vec<Rc<dyn Fn(&mut T, u32)>>,
}

impl<T> HostState<T> {
    pub fn new(data: T) -> Self {
        Self {
            data,
            funcs: Vec::new(),
            async_funcs: Vec::new(),
            pending: Vec::new(),
            resources: Resources::new(),
            host_dtors: Vec::new(),
        }
    }

    /// The store resource type for host resource type `type_id`, created on
    /// first use with `dtor` as its destructor.
    pub fn host_type(&mut self, type_id: std::any::TypeId, dtor: &Rc<dyn Fn(&mut T, u32)>) -> u32 {
        if let Some(&ty) = self.resources.host_types.get(&type_id) {
            return ty;
        }
        let ty = self.resources.new_type(HOST_TABLE);
        self.host_dtors.push(dtor.clone());
        self.resources.types[ty as usize].dtor = Some(Dtor::Host(self.host_dtors.len() as u32 - 1));
        self.resources.host_types.insert(type_id, ty);
        ty
    }

    /// Register a host function with this store, reusing its id if it's
    /// already registered.
    pub fn register(&mut self, call: &Rc<HostCall<T>>) -> u32 {
        if let Some(i) = self.funcs.iter().position(|f| Rc::ptr_eq(f, call)) {
            return i as u32;
        }
        self.funcs.push(call.clone());
        self.funcs.len() as u32 - 1
    }

    pub fn register_async(&mut self, call: &Rc<HostAsyncCall<T>>) -> u32 {
        if let Some(i) = self.async_funcs.iter().position(|f| Rc::ptr_eq(f, call)) {
            return i as u32;
        }
        self.async_funcs.push(call.clone());
        self.async_funcs.len() as u32 - 1
    }
}

impl<T> Dispatch for HostState<T> {
    fn call(&mut self, id: u32, args: u32, results: u32) {
        let f = self.funcs[id as usize].clone();
        let keep = f(&mut self.data, args, results);
        self.pending.push(keep);
    }
    fn post_return(&mut self, _id: u32) {
        self.pending.pop();
    }
    fn resources(&mut self) -> *mut Resources {
        &mut self.resources
    }
    fn host_dtor(&mut self, id: u32, rep: u32) {
        let f = self.host_dtors[id as usize].clone();
        f(&mut self.data, rep);
    }
    fn start_async(
        &mut self,
        id: u32,
        args: u32,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = FinishFn>>> {
        let f = self.async_funcs[id as usize].clone();
        f(&mut self.data, args)
    }
    fn push_pending(&mut self, keep: Box<dyn Any>) {
        self.pending.push(keep);
    }
}

thread_local! {
    static CURRENT: Cell<Option<*mut dyn Dispatch>> = const { Cell::new(None) };
}

/// Restores the previous store pointer when dropped, so calls can nest.
pub(crate) struct Entered(Option<*mut dyn Dispatch>);

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}

/// Make `state` the target of host calls until the guard drops.
pub(crate) fn enter<T: 'static>(state: &mut HostState<T>) -> Entered {
    let p: *mut dyn Dispatch = state as *mut HostState<T>;
    Entered(CURRENT.replace(Some(p)))
}

fn current() -> *mut dyn Dispatch {
    CURRENT
        .get()
        .expect("guest called a host function outside of a store call")
}

pub extern "C" fn cc_host_dispatch(id: i32, args: i32, results: i32) {
    // SAFETY: the pointer is set by `enter` from a `&mut HostState` that is
    // exclusively borrowed for the whole guest call.
    unsafe { (*current()).call(id as u32, args as u32, results as u32) }
}

pub extern "C" fn cc_host_post_return(id: i32) {
    unsafe { (*current()).post_return(id as u32) }
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

/// The host's own handle table (for `ResourceAny` values held by Rust).
pub const HOST_TABLE: u32 = 0;

#[derive(Clone, Copy, Debug)]
struct Handle {
    rep: u32,
    ty: u32,
    own: bool,
    /// Outstanding borrows lent from this handle.
    lends: u32,
    /// For a borrow handle: the handle it was lent from.
    lender: Option<(u32, u32)>,
}

#[derive(Default)]
struct HandleTable {
    slots: Vec<Option<Handle>>,
    free: Vec<u32>,
}

impl HandleTable {
    /// Handles are 1-based; 0 is never a valid handle.
    fn insert(&mut self, h: Handle) -> u32 {
        match self.free.pop() {
            Some(i) => {
                self.slots[i as usize] = Some(h);
                i + 1
            }
            None => {
                self.slots.push(Some(h));
                self.slots.len() as u32
            }
        }
    }
    fn get_mut(&mut self, handle: u32) -> &mut Handle {
        self.slots
            .get_mut(handle.wrapping_sub(1) as usize)
            .and_then(Option::as_mut)
            .unwrap_or_else(|| panic!("invalid resource handle {handle}"))
    }
    fn remove(&mut self, handle: u32) -> Handle {
        let h = self
            .slots
            .get_mut(handle.wrapping_sub(1) as usize)
            .and_then(Option::take)
            .unwrap_or_else(|| panic!("invalid resource handle {handle}"));
        self.free.push(handle - 1);
        h
    }
}

#[derive(Clone, Copy, Debug)]
enum Dtor {
    /// A guest destructor: an index into the host function table.
    Guest(u32),
    /// A Rust destructor registered with the store.
    Host(u32),
}

#[derive(Clone, Copy, Debug)]
struct ResType {
    /// The table of the component instance that implements the resource:
    /// borrows lent *into* it arrive as the bare rep.
    home_table: u32,
    dtor: Option<Dtor>,
}

enum Lent {
    /// Lent as a rep into the implementing instance.
    Rep { table: u32, handle: u32 },
    /// Lent as a borrow handle `borrow` in table `to`.
    Handle {
        table: u32,
        handle: u32,
        to: u32,
        borrow: u32,
    },
}

#[derive(Default)]
pub(crate) struct Resources {
    tables: Vec<HandleTable>,
    types: Vec<ResType>,
    frames: Vec<Vec<Lent>>,
    /// Host resource types by Rust type.
    host_types: std::collections::HashMap<std::any::TypeId, u32>,
}

impl Resources {
    pub fn new() -> Self {
        let mut r = Self::default();
        r.tables.push(HandleTable::default()); // HOST_TABLE
        r
    }
    pub fn new_table(&mut self) -> u32 {
        self.tables.push(HandleTable::default());
        self.tables.len() as u32 - 1
    }
    pub fn new_type(&mut self, home_table: u32) -> u32 {
        self.types.push(ResType {
            home_table,
            dtor: None,
        });
        self.types.len() as u32 - 1
    }
    pub fn set_dtor(&mut self, ty: u32, dtor: u32) {
        self.types[ty as usize].dtor = Some(Dtor::Guest(dtor));
    }

    pub fn host_type_of(&self, t: std::any::TypeId) -> Option<u32> {
        self.host_types.get(&t).copied()
    }

    /// A new own handle in the host table (a host resource leaving Rust).
    pub fn host_new(&mut self, ty: u32, rep: u32) -> u32 {
        self.new_handle(HOST_TABLE, ty, rep)
    }

    /// Take an own handle out of the host table, returning its rep.
    pub fn host_take(&mut self, ty: u32, handle: u32) -> u32 {
        self.take_own(HOST_TABLE, ty, handle).rep
    }

    fn checked(&mut self, table: u32, ty: u32, handle: u32) -> &mut Handle {
        let h = self.tables[table as usize].get_mut(handle);
        assert_eq!(h.ty, ty, "resource handle {handle} has the wrong type");
        h
    }

    fn new_handle(&mut self, table: u32, ty: u32, rep: u32) -> u32 {
        self.tables[table as usize].insert(Handle {
            rep,
            ty,
            own: true,
            lends: 0,
            lender: None,
        })
    }

    fn rep(&mut self, table: u32, ty: u32, handle: u32) -> u32 {
        self.checked(table, ty, handle).rep
    }

    /// Remove an own handle that can be moved or destroyed.
    fn take_own(&mut self, table: u32, ty: u32, handle: u32) -> Handle {
        let h = *self.checked(table, ty, handle);
        assert!(h.own, "resource handle {handle} is a borrow, not owned");
        assert_eq!(h.lends, 0, "resource handle {handle} is still lent out");
        self.tables[table as usize].remove(handle)
    }

    fn transfer(&mut self, from: u32, to: u32, ty: u32, handle: u32) -> u32 {
        let h = self.take_own(from, ty, handle);
        self.tables[to as usize].insert(h)
    }

    fn borrow(&mut self, from: u32, to: u32, ty: u32, handle: u32) -> u32 {
        let src = self.checked(from, ty, handle);
        src.lends += 1;
        let rep = src.rep;
        let home = self.types[ty as usize].home_table;
        let frame = self.frames.last_mut().expect("borrow outside a call scope");
        if to == home {
            frame.push(Lent::Rep {
                table: from,
                handle,
            });
            rep
        } else {
            let b = self.tables[to as usize].insert(Handle {
                rep,
                ty,
                own: false,
                lends: 0,
                lender: Some((from, handle)),
            });
            self.frames.last_mut().unwrap().push(Lent::Handle {
                table: from,
                handle,
                to,
                borrow: b,
            });
            b
        }
    }

    fn unlend(&mut self, table: u32, handle: u32) {
        if let Some(Some(h)) = self.tables[table as usize]
            .slots
            .get_mut(handle.wrapping_sub(1) as usize)
        {
            h.lends = h.lends.saturating_sub(1);
        }
    }

    fn exit(&mut self) {
        for lent in self.frames.pop().expect("unbalanced call scope") {
            match lent {
                Lent::Rep { table, handle } => self.unlend(table, handle),
                Lent::Handle {
                    table,
                    handle,
                    to,
                    borrow,
                } => {
                    // The callee should have dropped it; be lenient and drop it now.
                    let slot = &mut self.tables[to as usize].slots[(borrow - 1) as usize];
                    if slot.is_some_and(|b| b.lender == Some((table, handle))) {
                        self.tables[to as usize].remove(borrow);
                    }
                    self.unlend(table, handle);
                }
            }
        }
    }

    /// `resource.drop`. Returns `(dtor, rep)` to run after releasing the
    /// state borrow, since a destructor may re-enter.
    fn drop_handle(&mut self, table: u32, ty: u32, handle: u32) -> Option<(Dtor, u32)> {
        let h = *self.checked(table, ty, handle);
        if !h.own {
            self.tables[table as usize].remove(handle);
            if let Some((lt, lh)) = h.lender {
                self.unlend(lt, lh);
                // It no longer needs cleaning up when the call ends.
                for f in self.frames.iter_mut().rev() {
                    if let Some(i) = f.iter().position(
                        |l| matches!(l, Lent::Handle { to, borrow, .. } if *to == table && *borrow == handle),
                    ) {
                        f.remove(i);
                        break;
                    }
                }
            }
            return None;
        }
        let h = self.take_own(table, ty, handle);
        self.types[ty as usize].dtor.map(|d| (d, h.rep))
    }
}

fn resources() -> *mut Resources {
    // SAFETY: see cc_host_dispatch.
    unsafe { (*current()).resources() }
}

fn run_dtor(d: Option<(Dtor, u32)>) {
    match d {
        Some((Dtor::Guest(idx), rep)) => {
            // SAFETY: `idx` is a host-table slot holding the guest's
            // destructor, whose core type is (i32) -> ().
            let f = unsafe { core::mem::transmute::<usize, extern "C" fn(i32)>(idx as usize) };
            f(rep as i32);
        }
        Some((Dtor::Host(id), rep)) => unsafe { (*current()).host_dtor(id, rep) },
        None => {}
    }
}

/// Run `f` against the current store's resource state. Only valid while a
/// store is entered (inside a host → guest call or a host function).
pub(crate) fn with_resources<X>(f: impl FnOnce(&mut Resources) -> X) -> X {
    unsafe { f(&mut *resources()) }
}

pub extern "C" fn cc_resource_new(table: i32, ty: i32, rep: i32) -> i32 {
    unsafe { (*resources()).new_handle(table as u32, ty as u32, rep as u32) as i32 }
}

pub extern "C" fn cc_resource_rep(table: i32, ty: i32, handle: i32) -> i32 {
    unsafe { (*resources()).rep(table as u32, ty as u32, handle as u32) as i32 }
}

pub extern "C" fn cc_resource_drop(table: i32, ty: i32, handle: i32) {
    let d = unsafe { (*resources()).drop_handle(table as u32, ty as u32, handle as u32) };
    run_dtor(d);
}

pub extern "C" fn cc_resource_transfer(from: i32, to: i32, ty: i32, handle: i32) -> i32 {
    unsafe { (*resources()).transfer(from as u32, to as u32, ty as u32, handle as u32) as i32 }
}

pub extern "C" fn cc_resource_borrow(from: i32, to: i32, ty: i32, handle: i32) -> i32 {
    unsafe { (*resources()).borrow(from as u32, to as u32, ty as u32, handle as u32) as i32 }
}

pub extern "C" fn cc_call_enter() {
    unsafe { (*resources()).frames.push(Vec::new()) }
}

pub extern "C" fn cc_call_exit() {
    unsafe { (*resources()).exit() }
}

/// Drop a host-held handle (from `ResourceAny::resource_drop`), running the
/// destructor. Must be called while the store is entered.
pub(crate) fn drop_host_handle(handle: u32) {
    let d = unsafe {
        let r = &mut *resources();
        let ty = r.tables[HOST_TABLE as usize].get_mut(handle).ty;
        r.drop_handle(HOST_TABLE, ty, handle)
    };
    run_dtor(d);
}

// ---------------------------------------------------------------------------
// Stubs
// ---------------------------------------------------------------------------

thread_local! {
    static STUB_NAMES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn register_stub(name: &str) -> u32 {
    STUB_NAMES.with_borrow_mut(|v| {
        if let Some(i) = v.iter().position(|n| n == name) {
            return i as u32;
        }
        v.push(name.to_string());
        v.len() as u32 - 1
    })
}

/// Called by a stubbed import just before it traps.
pub extern "C" fn cc_stub_called(id: i32) {
    let name = STUB_NAMES.with_borrow(|v| v.get(id as usize).cloned().unwrap_or_default());
    web_sys::console::error_1(&format!("crosscomponent: called stubbed import `{name}`").into());
}

// ---------------------------------------------------------------------------
// Async host calls (JSPI)
// ---------------------------------------------------------------------------

thread_local! {
    /// Stores with an async host call in flight, by token.
    static TOKENS: std::cell::RefCell<Vec<Option<*mut dyn Dispatch>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static SUSPENDING: std::cell::OnceCell<wasm_bindgen::JsValue> = const { std::cell::OnceCell::new() };
}

fn take_token(ptr: *mut dyn Dispatch) -> u32 {
    TOKENS.with_borrow_mut(|t| match t.iter().position(Option::is_none) {
        Some(i) => {
            t[i] = Some(ptr);
            i as u32
        }
        None => {
            t.push(Some(ptr));
            t.len() as u32 - 1
        }
    })
}

/// Called by an adapter right after an async host call resumes: make that
/// call's store current again (other stores may have run meanwhile).
pub extern "C" fn cc_reenter(token: i32) {
    let ptr = TOKENS.with_borrow_mut(|t| t[token as usize].take().expect("stale async token"));
    CURRENT.set(Some(ptr));
}

/// The JSPI `Suspending` import every async host adapter calls:
/// `(func_id, args_ptr, results_ptr) -> token`. One per thread; it finds the
/// store through the thread-local pointer, like the sync dispatcher.
pub(crate) fn suspending_dispatch() -> wasm_bindgen::JsValue {
    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::Closure;
    SUSPENDING.with(|cell| {
        cell.get_or_init(|| {
            let f = Closure::<dyn Fn(i32, i32, i32) -> js_sys::Promise>::new(
                |id: i32, args: i32, results: i32| {
                    let ptr = current();
                    let token = take_token(ptr);
                    // SAFETY: the store is exclusively borrowed by the
                    // `call_async` future driving this guest call.
                    let fut = unsafe { (*ptr).start_async(id as u32, args as u32) };
                    wasm_bindgen_futures::future_to_promise(async move {
                        let finish = fut.await;
                        // Lowering may touch resources, so enter the store.
                        let prev = CURRENT.replace(Some(ptr));
                        let keep = finish(results as u32);
                        unsafe { (*ptr).push_pending(keep) };
                        CURRENT.set(prev);
                        Ok(wasm_bindgen::JsValue::from(token))
                    })
                },
            );
            let s = js_sys::WebAssembly::Suspending::new(f.as_ref().unchecked_ref());
            f.forget();
            s.into()
        })
        .clone()
    })
}
