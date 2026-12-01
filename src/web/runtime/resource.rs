//! Host-side handles to guest resources.

use std::marker::PhantomData;

use super::host_abi::{Lift, Lower, LowerCx};
use super::host_func::{self, HOST_TABLE};
use super::{ANY_RESOURCE, AsContextMut};
use crate::shared::abi::ValType;
use crate::shared::typed::ComponentType;

/// An owned resource handle held by the Rust host, of any resource type.
///
/// It's received as an `own<T>` result and can be passed back as an
/// `own<T>` param, which *moves* it into the guest (it can't be used
/// afterwards). The resource type is checked when the handle moves. Drop it
/// with [`ResourceAny::resource_drop`] to run the guest's destructor.
#[derive(Debug, PartialEq, Eq)]
pub struct ResourceAny {
    handle: u32,
}

/// A borrow of a host-held resource, for `borrow<T>` params. It's only
/// valid for the call it's passed to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowAny {
    handle: u32,
}

impl ResourceAny {
    pub(crate) fn handle(&self) -> u32 {
        self.handle
    }

    pub fn borrow(&self) -> BorrowAny {
        BorrowAny {
            handle: self.handle,
        }
    }

    /// Drop the resource, running its destructor if it has one.
    pub fn resource_drop(self, mut store: impl AsContextMut) {
        let store = store.as_context_mut().0;
        let _entered = host_func::enter(store);
        host_func::drop_host_handle(self.handle);
    }
}

impl ComponentType for ResourceAny {
    fn ty() -> ValType {
        ValType::Own(ANY_RESOURCE)
    }
    const SIZE: u32 = 4;
    const ALIGN: u32 = 4;
}

impl ComponentType for BorrowAny {
    fn ty() -> ValType {
        ValType::Borrow(ANY_RESOURCE)
    }
    const SIZE: u32 = 4;
    const ALIGN: u32 = 4;
}

unsafe impl Lower for ResourceAny {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe { (dst as *mut u32).write_unaligned(self.handle) }
    }
}

unsafe impl Lift for ResourceAny {
    unsafe fn load(src: *const u8) -> Self {
        Self {
            handle: unsafe { (src as *const u32).read_unaligned() },
        }
    }
}

unsafe impl Lower for BorrowAny {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        unsafe { (dst as *mut u32).write_unaligned(self.handle) }
    }
}

/// An owned handle to a resource *implemented by the Rust host*, as seen by
/// host functions: `rep` is whatever the host chose (typically an index into
/// a table in the store's data).
///
/// - As a **result**, `Resource::new_own(rep)` hands a new resource to the
///   guest.
/// - As a **param**, the guest gives up ownership, and the host must
///   eventually free whatever `rep` refers to.
///
/// The Rust type `R` identifies the resource type: register it with
/// [`super::LinkerInstance::resource`].
pub struct Resource<R> {
    rep: u32,
    _ty: PhantomData<fn() -> R>,
}

/// A borrowed host resource (`borrow<R>` param of a host function). Borrows
/// lent to the implementer arrive as the rep itself.
pub struct Borrow<R> {
    rep: u32,
    _ty: PhantomData<fn() -> R>,
}

impl<R> Resource<R> {
    pub fn new_own(rep: u32) -> Self {
        Self {
            rep,
            _ty: PhantomData,
        }
    }
    pub fn rep(&self) -> u32 {
        self.rep
    }
}

impl<R> Borrow<R> {
    pub fn rep(&self) -> u32 {
        self.rep
    }
}

impl<R> std::fmt::Debug for Resource<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Resource({})", self.rep)
    }
}

impl<R> std::fmt::Debug for Borrow<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Borrow({})", self.rep)
    }
}

impl<R> ComponentType for Resource<R> {
    fn ty() -> ValType {
        ValType::Own(ANY_RESOURCE)
    }
    const SIZE: u32 = 4;
    const ALIGN: u32 = 4;
}

impl<R> ComponentType for Borrow<R> {
    fn ty() -> ValType {
        ValType::Borrow(ANY_RESOURCE)
    }
    const SIZE: u32 = 4;
    const ALIGN: u32 = 4;
}

fn host_type<R: 'static>() -> u32 {
    host_func::with_resources(|r| r.host_type_of(std::any::TypeId::of::<R>())).unwrap_or_else(
        || {
            panic!(
                "host resource type {} is not registered with this store's linker",
                std::any::type_name::<R>()
            )
        },
    )
}

unsafe impl<R: 'static> Lower for Resource<R> {
    unsafe fn store(&self, dst: *mut u8, _: &mut LowerCx) {
        let ty = host_type::<R>();
        let h = host_func::with_resources(|r| r.host_new(ty, self.rep));
        unsafe { (dst as *mut u32).write_unaligned(h) }
    }
}

unsafe impl<R: 'static> Lift for Resource<R> {
    unsafe fn load(src: *const u8) -> Self {
        let h = unsafe { (src as *const u32).read_unaligned() };
        let ty = host_type::<R>();
        Self::new_own(host_func::with_resources(|r| r.host_take(ty, h)))
    }
}

unsafe impl<R: 'static> Lift for Borrow<R> {
    unsafe fn load(src: *const u8) -> Self {
        Self {
            rep: unsafe { (src as *const u32).read_unaligned() },
            _ty: PhantomData,
        }
    }
}

const _: u32 = HOST_TABLE;
