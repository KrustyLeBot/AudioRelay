//! Sets the headset's own playback volume to 100 % through the ALSA control
//! interface (`/dev/snd/controlC<card>`, raw ioctls like `alsa.rs`). The PC
//! applies the Windows volume before sending, so the receiver must not
//! attenuate a second time.

use std::ffi::CString;
use std::io;
use std::os::raw::{c_int, c_long, c_uint, c_ulong, c_void};

const IFACE_MIXER: c_int = 2;
const TYPE_BOOLEAN: c_int = 1;
const TYPE_INTEGER: c_int = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct ElemId {
    numid: c_uint,
    iface: c_int,
    device: c_uint,
    subdevice: c_uint,
    name: [u8; 44],
    index: c_uint,
}

#[repr(C)]
struct ElemList {
    offset: c_uint,
    space: c_uint,
    used: c_uint,
    count: c_uint,
    pids: *mut ElemId,
    reserved: [u8; 50],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IntRange {
    min: c_long,
    max: c_long,
    step: c_long,
}

#[repr(C)]
union InfoValue {
    integer: IntRange,
    integer64: [i64; 3],
    reserved: [u8; 128],
}

#[repr(C)]
struct ElemInfo {
    id: ElemId,
    kind: c_int,
    access: c_uint,
    count: c_uint,
    owner: c_int,
    value: InfoValue,
    reserved: [u8; 64],
}

#[repr(C)]
union ValueU {
    integer: [c_long; 128],
    integer64: [i64; 64],
    bytes: [u8; 512],
}

#[repr(C)]
struct ElemValue {
    id: ElemId,
    indirect: c_uint,
    value: ValueU,
    tail: [u8; 128],
}

const fn ioc(dir: c_ulong, nr: c_ulong, size: usize) -> c_ulong {
    (dir << 30) | ((size as c_ulong) << 16) | ((b'U' as c_ulong) << 8) | nr
}
const RW: c_ulong = 3;
const ELEM_LIST: c_ulong = ioc(RW, 0x10, std::mem::size_of::<ElemList>());
const ELEM_INFO: c_ulong = ioc(RW, 0x11, std::mem::size_of::<ElemInfo>());
const ELEM_READ: c_ulong = ioc(RW, 0x12, std::mem::size_of::<ElemValue>());
const ELEM_WRITE: c_ulong = ioc(RW, 0x13, std::mem::size_of::<ElemValue>());

fn ioctl(fd: c_int, req: c_ulong, arg: *mut c_void) -> io::Result<()> {
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn name(id: &ElemId) -> String {
    let n = id
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(id.name.len());
    String::from_utf8_lossy(&id.name[..n]).into_owned()
}

/// Puts every "Playback Volume" of `card` to its maximum and every
/// "Playback Switch" on. Returns the names of the controls changed.
pub fn max_playback(card: u32) -> io::Result<Vec<String>> {
    let path = CString::new(format!("/dev/snd/controlC{card}")).unwrap();
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let r = set_all(fd);
    unsafe { libc::close(fd) };
    r
}

fn set_all(fd: c_int) -> io::Result<Vec<String>> {
    let mut list: ElemList = unsafe { std::mem::zeroed() };
    ioctl(fd, ELEM_LIST, &mut list as *mut _ as *mut c_void)?;
    let n = list.count as usize;
    let mut ids: Vec<ElemId> = vec![unsafe { std::mem::zeroed() }; n];
    list.space = n as c_uint;
    list.pids = ids.as_mut_ptr();
    ioctl(fd, ELEM_LIST, &mut list as *mut _ as *mut c_void)?;
    let mut changed = Vec::new();
    for id in ids.iter().take(list.used as usize) {
        if id.iface != IFACE_MIXER {
            continue;
        }
        let nm = name(id);
        let is_vol = nm.contains("Playback Volume");
        let is_switch = nm.contains("Playback Switch");
        if !is_vol && !is_switch {
            continue;
        }
        let mut info: ElemInfo = unsafe { std::mem::zeroed() };
        info.id = *id;
        if ioctl(fd, ELEM_INFO, &mut info as *mut _ as *mut c_void).is_err() {
            continue;
        }
        let count = (info.count as usize).min(128);
        let target: c_long = match (info.kind, is_vol) {
            (TYPE_INTEGER, true) => unsafe { info.value.integer.max },
            (TYPE_BOOLEAN, false) => 1,
            _ => continue,
        };
        let mut v: ElemValue = unsafe { std::mem::zeroed() };
        v.id = *id;
        if ioctl(fd, ELEM_READ, &mut v as *mut _ as *mut c_void).is_err() {
            continue;
        }
        let cur = unsafe { &mut v.value.integer };
        if cur[..count].iter().all(|&x| x == target) {
            continue;
        }
        cur[..count].iter_mut().for_each(|x| *x = target);
        if ioctl(fd, ELEM_WRITE, &mut v as *mut _ as *mut c_void).is_ok() {
            changed.push(nm);
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel() {
        assert_eq!(std::mem::size_of::<ElemId>(), 64);
        assert_eq!(std::mem::size_of::<ElemInfo>(), 272);
        let long = std::mem::size_of::<c_long>();
        assert_eq!(
            std::mem::size_of::<ElemValue>(),
            if long == 8 { 1224 } else { 712 }
        );
    }
}
