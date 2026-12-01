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
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use super::Store;
use super::context::StoreContextMut;
use super::host_abi::{Lift, Lower, LowerCx, cc_host_realloc};
use super::values::{FuncCodec, Val};
use crate::shared::abi::ValType;
use crate::shared::error::{Error, Result};
use crate::shared::typed::ValTypes;
use crate::web::compile::fact::adapt::CalleeAbi;

/// A type-erased host function. It reads args from `args` and writes
/// results to `results` (both host addresses). The returned value keeps the
/// results' borrowed data alive until post-return.
pub(crate) type HostCall<T> = dyn Fn(StoreContextMut<'_, T>, u32, u32) -> Result<Box<dyn Any>>;

/// Lowers an async host function's results once its future completes.
/// It fails if a result value doesn't match its type (dynamic functions).
pub(crate) type FinishFn = Box<dyn FnOnce(u32) -> Result<Box<dyn Any>>>;

type LocalFuture<'a, X> = Pin<Box<dyn Future<Output = X> + 'a>>;

/// A type-erased async host function: lifts its args from `args`, then
/// returns a future that yields a [`FinishFn`]. The future may use the
/// store until it completes (see [`Dispatch::start_async`]); it gets the
/// store as a pointer so this type needs no `T: 'static` bound.
pub(crate) type HostAsyncCall<T> =
    dyn Fn(*mut Store<T>, u32) -> LocalFuture<'static, Result<FinishFn>>;

/// A host function on [`Val`]s, typed by whatever imports it.
pub(crate) type DynCall<T> = dyn Fn(StoreContextMut<'_, T>, &[Val], &mut [Val]) -> Result<()>;

/// An async host function on [`Val`]s.
pub(crate) type DynAsyncCall<T> = dyn for<'a> Fn(
    StoreContextMut<'a, T>,
    &'a [Val],
    &'a mut [Val],
) -> Box<dyn Future<Output = Result<()>> + 'a>;

pub(crate) enum HostKind<T> {
    Sync(Rc<HostCall<T>>),
    Async(Rc<HostAsyncCall<T>>),
    /// Untyped until linked: [`HostFuncDef::for_import`] makes a typed
    /// `Sync`/`Async` definition for each import it satisfies.
    Dynamic(Rc<DynCall<T>>),
    DynamicAsync(Rc<DynAsyncCall<T>>),
}

pub(crate) struct HostFuncDef<T> {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
    pub kind: HostKind<T>,
}

/// Lower `r` into the adapter's results buffer, keeping it alive until
/// post-return.
fn finish<R: ValTypes + Lower + 'static>(r: R, results: u32) -> Box<dyn Any> {
    let mut cx = LowerCx::default();
    // SAFETY: the adapter allocated R::SIZE bytes at `results`.
    unsafe { r.store(results as *mut u8, &mut cx) };
    Box::new(Pending {
        _value: Box::new((r, cx)),
        results,
        size: R::SIZE,
        align: R::ALIGN,
    })
}

/// Lift the args tuple and free its buffer.
///
/// # Safety
/// The adapter wrote a canonical `P` tuple at `args`, in a buffer it got
/// from `cc_host_realloc(P::ALIGN, P::SIZE)`.
unsafe fn take_args<P: ValTypes + Lift>(args: u32) -> P {
    let p = unsafe { P::load(args as *const u8) };
    cc_host_realloc(args as i32, P::SIZE as i32, P::ALIGN as i32, 0);
    p
}

/// Free the results buffer of a call that failed (the adapter traps and
/// never runs post-return).
fn free_results<R: ValTypes>(results: u32) {
    cc_host_realloc(results as i32, R::SIZE as i32, R::ALIGN as i32, 0);
}

impl<T: 'static> HostFuncDef<T> {
    pub fn wrap<P, R, F>(f: F) -> Self
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: Fn(StoreContextMut<'_, T>, P) -> Result<R> + 'static,
    {
        let call = move |cx: StoreContextMut<'_, T>, args: u32, results: u32| {
            let p = unsafe { take_args::<P>(args) };
            match f(cx, p) {
                Ok(r) => Ok(finish(r, results)),
                Err(e) => {
                    free_results::<R>(results);
                    Err(e)
                }
            }
        };
        Self {
            params: P::val_types(),
            results: R::val_types(),
            kind: HostKind::Sync(Rc::new(call)),
        }
    }

    /// An async host function. While its future is pending, the calling
    /// guest's stack is suspended (JSPI) and the browser's event loop keeps
    /// running. The future may use the store context throughout.
    pub fn wrap_async<P, R, F>(f: F) -> Self
    where
        P: ValTypes + Lift,
        R: ValTypes + Lower + 'static,
        F: for<'a> Fn(StoreContextMut<'a, T>, P) -> Box<dyn Future<Output = Result<R>> + 'a>
            + 'static,
    {
        let call = move |store: *mut Store<T>, args: u32| {
            let p = unsafe { take_args::<P>(args) };
            // SAFETY: see `Dispatch::start_async`.
            let cx = StoreContextMut(unsafe { &mut *store });
            let fut = Box::into_pin(f(cx, p));
            Box::pin(async move {
                let r = fut.await?;
                Ok(Box::new(move |results: u32| Ok(finish(r, results))) as FinishFn)
            }) as LocalFuture<'static, Result<FinishFn>>
        };
        Self {
            params: P::val_types(),
            results: R::val_types(),
            kind: HostKind::Async(Rc::new(call)),
        }
    }
}

impl<T: 'static> HostFuncDef<T> {
    /// Whether this definition takes its type from the import it satisfies.
    pub fn is_dynamic(&self) -> bool {
        matches!(self.kind, HostKind::Dynamic(_) | HostKind::DynamicAsync(_))
    }

    /// A dynamic definition, made concrete for an import of type `ty`.
    pub fn for_import(&self, ty: &crate::shared::types::FuncType) -> Self {
        let codec = Rc::new(FuncCodec::new(ty));
        let params = ty.param_types().map(|t| t.val_type()).collect();
        let results = ty.results.iter().map(|t| t.val_type()).collect();
        let kind = match &self.kind {
            HostKind::Dynamic(f) => {
                let f = f.clone();
                let call = move |cx: StoreContextMut<'_, T>, args: u32, results: u32| {
                    let params = unsafe { take_vals(&codec, args) };
                    let mut out = placeholders(codec.results.len());
                    let done = f(cx, &params, &mut out)
                        .and_then(|()| unsafe { finish_vals(&codec, out, results) });
                    if done.is_err() {
                        free_buffer(results, codec.results_layout);
                    }
                    done
                };
                HostKind::Sync(Rc::new(call) as Rc<HostCall<T>>)
            }
            HostKind::DynamicAsync(f) => {
                let f = f.clone();
                let call = move |store: *mut Store<T>, args: u32| {
                    let params = unsafe { take_vals(&codec, args) };
                    // SAFETY: see `Dispatch::start_async`.
                    let cx = StoreContextMut(unsafe { &mut *store });
                    let (f, codec) = (f.clone(), codec.clone());
                    Box::pin(async move {
                        let mut out = placeholders(codec.results.len());
                        Box::into_pin(f(cx, &params, &mut out)).await?;
                        drop(params);
                        Ok(Box::new(move |results: u32| unsafe {
                            finish_vals(&codec, out, results)
                        }) as FinishFn)
                    }) as LocalFuture<'static, Result<FinishFn>>
                };
                HostKind::Async(Rc::new(call) as Rc<HostAsyncCall<T>>)
            }
            _ => unreachable!("for_import on a typed host function"),
        };
        Self {
            params,
            results,
            kind,
        }
    }
}

fn placeholders(n: usize) -> Vec<Val> {
    (0..n).map(|_| Val::Bool(false)).collect()
}

fn free_buffer(ptr: u32, (size, align): (u32, u32)) {
    cc_host_realloc(ptr as i32, size as i32, align as i32, 0);
}

/// Lift the params tuple at `args` and free its buffer.
///
/// # Safety
/// As for [`take_args`], with `codec`'s params shape.
unsafe fn take_vals(codec: &FuncCodec, args: u32) -> Vec<Val> {
    let mut v = placeholders(codec.params.len());
    unsafe { FuncCodec::load(&codec.params, args as *const u8, &mut v) };
    free_buffer(args, codec.params_layout);
    v
}

/// Lower result values into the adapter's buffer, keeping them alive until
/// post-return. A value of the wrong type is an error (the guest traps;
/// the caller frees the buffer).
///
/// # Safety
/// The adapter allocated the results tuple at `results`.
unsafe fn finish_vals(codec: &FuncCodec, out: Vec<Val>, results: u32) -> Result<Box<dyn Any>> {
    let mut cx = LowerCx::default();
    unsafe { FuncCodec::store(&codec.results, &out, results as *mut u8, &mut cx)? };
    let (size, align) = codec.results_layout;
    Ok(Box::new(Pending {
        _value: Box::new((out, cx)),
        results,
        size,
        align,
    }))
}

impl<T> HostFuncDef<T> {
    /// The results buffer size and alignment, for freeing it on failure.
    fn results_layout(&self) -> (u32, u32) {
        let t = ValType::Record(self.results.clone());
        (t.size(), t.alignment())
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

/// Implemented by [`Store`]: what the `extern "C"` thunks need, without
/// knowing the store's data type.
pub(crate) trait Dispatch {
    /// Run sync host function `id`. Returns the adapter's status: 0, or 1
    /// if it failed (its error is kept for the caller).
    fn call(&mut self, id: u32, args: u32, results: u32) -> i32;
    fn post_return(&mut self, id: u32);
    fn resources(&mut self) -> *mut Resources;
    fn host_dtor(&mut self, id: u32, rep: u32);
    /// Start async host function `id`.
    ///
    /// The future holds a `'static` context made from this store's pointer.
    /// That's sound because the store stays exclusively borrowed by the
    /// `call_async` that's driving the suspended guest until the future
    /// completes, and nothing else can reach it meanwhile.
    ///
    /// Also returns whether the caller was already on the stack, to pass
    /// back to `finish_async`.
    fn start_async(&mut self, id: u32, args: u32)
    -> (LocalFuture<'static, Result<FinishFn>>, bool);
    /// An async call's results are ready (or it failed: `Err`).
    fn finish_async(
        &mut self,
        id: u32,
        done: Result<Box<dyn Any>>,
        results: u32,
        was_on_stack: bool,
    ) -> i32;
}

/// A host function as linked into one importing instance.
pub(crate) struct Linked<C: ?Sized> {
    pub call: Rc<C>,
    /// The importing (calling) component instance. It's on the stack while
    /// the host function runs, so it can't be re-entered.
    pub caller: u32,
    /// Results buffer `(size, align)`.
    results: (u32, u32),
}

pub(crate) struct HostState<T> {
    pub data: T,
    pub funcs: Vec<Linked<HostCall<T>>>,
    pub async_funcs: Vec<Linked<HostAsyncCall<T>>>,
    pending: Vec<Box<dyn Any>>,
    pub resources: Resources,
    host_dtors: Vec<Rc<dyn Fn(&mut T, u32)>>,
    /// The error of the host function that just failed, until the call
    /// that entered the guest reports it.
    pub trap: Option<Error>,
    /// Per instance: whether it's on the stack (entered from the host, or
    /// calling a host function). The component model forbids re-entering
    /// an instance that's on the stack.
    pub on_stack: Vec<bool>,
    /// A guest in this store trapped: nothing in it may be entered again.
    /// Matches wasmtime, which poisons the whole store, since a trap can
    /// leave state shared between instances (handle tables) inconsistent.
    pub trapped: bool,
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
            trap: None,
            on_stack: Vec::new(),
            trapped: false,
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

    /// Register host function `def` as imported by instance `caller`.
    pub fn register(&mut self, def: &HostFuncDef<T>, caller: u32) -> CalleeAbi {
        let results = def.results_layout();
        fn find<C: ?Sized>(v: &[Linked<C>], call: &Rc<C>, caller: u32) -> Option<u32> {
            v.iter()
                .position(|l| Rc::ptr_eq(&l.call, call) && l.caller == caller)
                .map(|i| i as u32)
        }
        match &def.kind {
            HostKind::Sync(call) => {
                let func_id = find(&self.funcs, call, caller).unwrap_or_else(|| {
                    self.funcs.push(Linked {
                        call: call.clone(),
                        caller,
                        results,
                    });
                    self.funcs.len() as u32 - 1
                });
                CalleeAbi::Host { func_id }
            }
            HostKind::Async(call) => {
                let func_id = find(&self.async_funcs, call, caller).unwrap_or_else(|| {
                    self.async_funcs.push(Linked {
                        call: call.clone(),
                        caller,
                        results,
                    });
                    self.async_funcs.len() as u32 - 1
                });
                CalleeAbi::HostAsync { func_id }
            }
            HostKind::Dynamic(_) | HostKind::DynamicAsync(_) => {
                unreachable!("dynamic host functions are made concrete per import")
            }
        }
    }

    /// Mark instance `id` as on (or off) the stack, returning whether it was.
    pub fn set_on_stack(&mut self, id: u32, on: bool) -> bool {
        let i = id as usize;
        if i >= self.on_stack.len() {
            self.on_stack.resize(i + 1, false);
        }
        std::mem::replace(&mut self.on_stack[i], on)
    }

    /// Enter instance `id` from the host: fails if it's already on the
    /// stack. (`id` is always in range: instantiation sizes `on_stack`.)
    #[inline(always)]
    pub fn enter_instance(&mut self, id: u32) -> Result<()> {
        let slot = &mut self.on_stack[id as usize];
        if *slot || self.trapped {
            return Err(reentry_error(self.trapped));
        }
        *slot = true;
        Ok(())
    }

    /// A guest trapped: refuse to enter anything in this store from now on.
    pub fn poison(&mut self) {
        self.trapped = true;
    }

    #[inline(always)]
    pub fn leave_instance(&mut self, id: u32) {
        self.on_stack[id as usize] = false;
    }
}

#[cold]
fn reentry_error(trapped: bool) -> Error {
    Error::Trap(if trapped {
        "cannot enter component instance: a guest in this store trapped".into()
    } else {
        "cannot enter a component instance that is already on the stack".into()
    })
}

impl<T: 'static> Dispatch for Store<T> {
    fn call(&mut self, id: u32, args: u32, results: u32) -> i32 {
        let l = &self.host.funcs[id as usize];
        let (f, caller) = (l.call.clone(), l.caller);
        let was = self.host.set_on_stack(caller, true);
        let r = f(StoreContextMut(self), args, results);
        self.host.set_on_stack(caller, was);
        match r {
            Ok(keep) => {
                self.host.pending.push(keep);
                0
            }
            Err(e) => {
                self.host.trap = Some(e);
                1
            }
        }
    }
    fn post_return(&mut self, _id: u32) {
        self.host.pending.pop();
    }
    fn resources(&mut self) -> *mut Resources {
        &mut self.host.resources
    }
    fn host_dtor(&mut self, id: u32, rep: u32) {
        let f = self.host.host_dtors[id as usize].clone();
        f(&mut self.host.data, rep);
    }
    fn start_async(
        &mut self,
        id: u32,
        args: u32,
    ) -> (LocalFuture<'static, Result<FinishFn>>, bool) {
        let l = &self.host.async_funcs[id as usize];
        let (f, caller) = (l.call.clone(), l.caller);
        // The caller stays on the stack until `finish_async`.
        let was = self.host.set_on_stack(caller, true);
        (f(self as *mut Store<T>, args), was)
    }
    fn finish_async(
        &mut self,
        id: u32,
        done: Result<Box<dyn Any>>,
        results: u32,
        was_on_stack: bool,
    ) -> i32 {
        let l = &self.host.async_funcs[id as usize];
        let (caller, (size, align)) = (l.caller, l.results);
        self.host.set_on_stack(caller, was_on_stack);
        match done {
            Ok(keep) => {
                self.host.pending.push(keep);
                0
            }
            Err(e) => {
                cc_host_realloc(results as i32, size as i32, align as i32, 0);
                self.host.trap = Some(e);
                1
            }
        }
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

/// Make `store` the target of host calls until the guard drops.
pub(crate) fn enter<T: 'static>(store: &mut Store<T>) -> Entered {
    let p: *mut dyn Dispatch = store as *mut Store<T>;
    Entered(CURRENT.replace(Some(p)))
}

fn current() -> *mut dyn Dispatch {
    CURRENT
        .get()
        .expect("guest called a host function outside of a store call")
}

pub extern "C" fn cc_host_dispatch(id: i32, args: i32, results: i32) -> i32 {
    // SAFETY: the pointer is set by `enter` from a `&mut Store` that is
    // exclusively borrowed for the whole guest call, and isn't used by its
    // owner until the guest returns.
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
    /// Per instance using wasmtime's fused adapters: its resource tables
    /// (plan indices) → (handle table, resource type).
    adapter_maps: Vec<(Vec<u32>, Vec<u32>)>,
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

    pub fn add_adapter_map(&mut self, tables: Vec<u32>, types: Vec<u32>) -> u32 {
        self.adapter_maps.push((tables, types));
        self.adapter_maps.len() as u32 - 1
    }

    fn adapter_table(&self, map: u32, idx: u32) -> (u32, u32) {
        let (t, ty) = &self.adapter_maps[map as usize];
        (t[idx as usize], ty[idx as usize])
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

// Hooks for wasmtime's fused adapters (calls between nested components),
// mapped onto the same handle tables.

pub extern "C" fn cc_adapter_transfer_own(map: i32, handle: i32, src: i32, dst: i32) -> i32 {
    let r = unsafe { &mut *resources() };
    let (from, ty) = r.adapter_table(map as u32, src as u32);
    let (to, _) = r.adapter_table(map as u32, dst as u32);
    r.transfer(from, to, ty, handle as u32) as i32
}

pub extern "C" fn cc_adapter_transfer_borrow(map: i32, handle: i32, src: i32, dst: i32) -> i32 {
    let r = unsafe { &mut *resources() };
    let (from, ty) = r.adapter_table(map as u32, src as u32);
    let (to, _) = r.adapter_table(map as u32, dst as u32);
    r.borrow(from, to, ty, handle as u32) as i32
}

/// A borrow lent to the instance that implements the resource: its rep.
pub extern "C" fn cc_adapter_borrow_to_owner(map: i32, handle: i32, src: i32) -> i32 {
    let r = unsafe { &mut *resources() };
    let (from, ty) = r.adapter_table(map as u32, src as u32);
    let home = r.types[ty as usize].home_table;
    r.borrow(from, home, ty, handle as u32) as i32
}

/// No limit on the string bytes an adapter copies.
pub extern "C" fn cc_adapter_hostcall_fuel() -> i64 {
    i64::MAX
}

pub extern "C" fn cc_adapter_enter(_callee_async: i32, _callee_instance: i32) {
    cc_call_enter()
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
    /// Async host calls in flight, by token: the store and, once the call
    /// is done, the adapter's status.
    static TOKENS: std::cell::RefCell<Vec<Option<(*mut dyn Dispatch, i32)>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static SUSPENDING: std::cell::OnceCell<wasm_bindgen::JsValue> = const { std::cell::OnceCell::new() };
}

fn take_token(ptr: *mut dyn Dispatch) -> u32 {
    TOKENS.with_borrow_mut(|t| match t.iter().position(Option::is_none) {
        Some(i) => {
            t[i] = Some((ptr, 0));
            i as u32
        }
        None => {
            t.push(Some((ptr, 0)));
            t.len() as u32 - 1
        }
    })
}

/// Called by an adapter right after an async host call resumes: make that
/// call's store current again (other stores may have run meanwhile).
/// Returns non-zero if the host function failed.
pub extern "C" fn cc_reenter(token: i32) -> i32 {
    let (ptr, status) =
        TOKENS.with_borrow_mut(|t| t[token as usize].take().expect("stale async token"));
    CURRENT.set(Some(ptr));
    status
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
                    let (fut, was) = unsafe { (*ptr).start_async(id as u32, args as u32) };
                    wasm_bindgen_futures::future_to_promise(async move {
                        let done = fut.await;
                        // Lowering may touch resources, so enter the store.
                        let prev = CURRENT.replace(Some(ptr));
                        let done = done.and_then(|finish| finish(results as u32));
                        let status =
                            unsafe { (*ptr).finish_async(id as u32, done, results as u32, was) };
                        CURRENT.set(prev);
                        TOKENS.with_borrow_mut(|t| {
                            if let Some(e) = &mut t[token as usize] {
                                e.1 = status;
                            }
                        });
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
