//! The few libc calls the server needs, declared directly (Linux x86_64 and aarch64), so the
//! crate stays dependency-free.
use std::ffi::c_void;

pub const SOL_SOCKET: i32 = 1;
pub const SCM_RIGHTS: i32 = 1;
pub const SO_PEERCRED: i32 = 17;
pub const MSG_DONTWAIT: i32 = 0x40;
pub const MSG_NOSIGNAL: i32 = 0x4000;
pub const MSG_CTRUNC: i32 = 8;
pub const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;
pub const EPOLLIN: u32 = 1;
pub const EPOLLOUT: u32 = 4;
pub const EPOLLERR: u32 = 8;
pub const EPOLLHUP: u32 = 0x10;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CTL_MOD: i32 = 3;
pub const EPOLL_CLOEXEC: i32 = 0x80000;
pub const EFD_CLOEXEC: i32 = 0x80000;
pub const EFD_NONBLOCK: i32 = 0x800;
pub const LOCK_EX: i32 = 2;
pub const LOCK_NB: i32 = 4;
pub const EAGAIN: i32 = 11;
pub const EINTR: i32 = 4;

#[repr(C)]
pub struct iovec {
    pub base: *mut c_void,
    pub len: usize,
}
#[repr(C)]
pub struct msghdr {
    pub name: *mut c_void,
    pub namelen: u32,
    pub iov: *mut iovec,
    pub iovlen: usize,
    pub control: *mut c_void,
    pub controllen: usize,
    pub flags: i32,
}
#[repr(C)]
pub struct cmsghdr {
    pub len: usize,
    pub level: i32,
    pub kind: i32,
}
#[repr(C)]
pub struct ucred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}
/// Packed on x86_64 only, as in the kernel ABI.
#[cfg_attr(target_arch = "x86_64", repr(C, packed))]
#[cfg_attr(not(target_arch = "x86_64"), repr(C))]
#[derive(Clone, Copy)]
pub struct epoll_event {
    pub events: u32,
    pub data: u64,
}

extern "C" {
    pub fn recvmsg(fd: i32, msg: *mut msghdr, flags: i32) -> isize;
    pub fn sendmsg(fd: i32, msg: *const msghdr, flags: i32) -> isize;
    pub fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
    pub fn epoll_create1(flags: i32) -> i32;
    pub fn epoll_ctl(epfd: i32, op: i32, fd: i32, ev: *mut epoll_event) -> i32;
    pub fn epoll_wait(epfd: i32, events: *mut epoll_event, max: i32, timeout: i32) -> i32;
    pub fn eventfd(init: u32, flags: i32) -> i32;
    pub fn flock(fd: i32, op: i32) -> i32;
    pub fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
    pub fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
}

pub fn cmsg_align(n: usize) -> usize {
    (n + 7) & !7
}
pub fn cmsg_space(data: usize) -> usize {
    cmsg_align(std::mem::size_of::<cmsghdr>()) + cmsg_align(data)
}
pub fn cmsg_len(data: usize) -> usize {
    cmsg_align(std::mem::size_of::<cmsghdr>()) + data
}

pub const PROT_READ: i32 = 1;
pub const MAP_SHARED: i32 = 1;
pub const MAP_PRIVATE: i32 = 2;
pub const MAP_FIXED: i32 = 0x10;
pub const MAP_ANONYMOUS: i32 = 0x20;
pub const SIGBUS: i32 = 7;
pub const SA_SIGINFO: i32 = 4;
pub const SA_NODEFER: i32 = 0x4000_0000;
pub const _SC_PAGESIZE: i32 = 30;
pub const POLLIN: i16 = 0x0001;
pub const POLLOUT: i16 = 0x0004;
pub const F_GETFL: i32 = 3;
pub const F_SETFL: i32 = 4;
pub const O_NONBLOCK: i32 = 0x800;

#[repr(C)]
pub struct pollfd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

/// glibc/musl 64-bit layout (x86_64 and aarch64).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct sigaction_t {
    pub handler: usize,
    pub mask: [u64; 16],
    pub flags: i32,
    pub restorer: usize,
}
extern "C" {
    pub fn mmap(
        addr: *mut c_void,
        len: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        off: i64,
    ) -> *mut c_void;
    pub fn munmap(addr: *mut c_void, len: usize) -> i32;
    pub fn sigaction(sig: i32, act: *const sigaction_t, old: *mut sigaction_t) -> i32;
    pub fn sysconf(name: i32) -> isize;
    pub fn poll(fds: *mut pollfd, nfds: u64, timeout: i32) -> i32;
    pub fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

pub const MFD_CLOEXEC: u32 = 1;
pub const O_CLOEXEC: i32 = 0x80000;
extern "C" {
    pub fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
    pub fn pipe2(fds: *mut i32, flags: i32) -> i32;
}
