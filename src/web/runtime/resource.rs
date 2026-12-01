//! Host-side handles to guest resources.

use super::host_abi::{Lift, Lower, LowerCx};
use super::host_func::{self, HOST_TABLE};
use super::{ANY_RESOURCE, Store};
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
    pub fn borrow(&self) -> BorrowAny {
        BorrowAny {
            handle: self.handle,
        }
    }

    /// Drop the resource, running its destructor if it has one.
    pub fn resource_drop<T: 'static>(self, store: &mut Store<T>) {
        let _entered = host_func::enter(&mut store.host);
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

// Host handles live in the host table; keep the constant referenced.
const _: u32 = HOST_TABLE;
