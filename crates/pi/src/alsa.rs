//! Minimal direct ALSA PCM access through the kernel ioctl interface
//! (`/dev/snd/pcmC*D*[pc]`), in the spirit of tinyalsa.
//!
//! Talking to the kernel directly means no libasound, no plugins, no
//! PulseAudio/PipeWire: the binary stays fully static and every write goes
//! straight to the `hw:` device. Only the ioctls whose layout does not depend
//! on `time_t` are used, so the same code is valid on 32-bit (time64 musl)
//! and 64-bit ARM.

use std::ffi::CString;
use std::io;
use std::os::raw::{c_int, c_long, c_uint, c_ulong, c_void};

const SNDRV_PCM_HW_PARAM_ACCESS: usize = 0;
const SNDRV_PCM_HW_PARAM_FORMAT: usize = 1;
const SNDRV_PCM_HW_PARAM_SUBFORMAT: usize = 2;
const SNDRV_PCM_HW_PARAM_FIRST_INTERVAL: usize = 8;
const SNDRV_PCM_HW_PARAM_SAMPLE_BITS: usize = 8;
const SNDRV_PCM_HW_PARAM_FRAME_BITS: usize = 9;
const SNDRV_PCM_HW_PARAM_CHANNELS: usize = 10;
const SNDRV_PCM_HW_PARAM_RATE: usize = 11;
const SNDRV_PCM_HW_PARAM_PERIOD_SIZE: usize = 13;
const SNDRV_PCM_HW_PARAM_PERIODS: usize = 15;
const SNDRV_PCM_HW_PARAM_BUFFER_SIZE: usize = 17;

const SNDRV_PCM_ACCESS_RW_INTERLEAVED: u32 = 3;
const SNDRV_PCM_FORMAT_S16_LE: u32 = 2;
const SNDRV_PCM_SUBFORMAT_STD: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy)]
struct SndMask {
    bits: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SndInterval {
    min: c_uint,
    max: c_uint,
    /// Bit 0 openmin, bit 1 openmax, bit 2 integer, bit 3 empty.
    flags: c_uint,
}

#[repr(C)]
struct HwParams {
    flags: c_uint,
    masks: [SndMask; 3],
    mres: [SndMask; 5],
    intervals: [SndInterval; 12],
    ires: [SndInterval; 9],
    rmask: c_uint,
    cmask: c_uint,
    info: c_uint,
    msbits: c_uint,
    rate_num: c_uint,
    rate_den: c_uint,
    fifo_size: c_ulong,
    reserved: [u8; 64],
}

#[repr(C)]
struct SwParams {
    tstamp_mode: c_int,
    period_step: c_uint,
    sleep_min: c_uint,
    avail_min: c_ulong,
    xfer_align: c_ulong,
    start_threshold: c_ulong,
    stop_threshold: c_ulong,
    silence_threshold: c_ulong,
    silence_size: c_ulong,
    boundary: c_ulong,
    proto: c_uint,
    tstamp_type: c_uint,
    reserved: [u8; 56],
}

#[repr(C)]
struct XferI {
    result: c_long,
    buf: *mut c_void,
    frames: c_ulong,
}

const fn ioc(dir: c_ulong, nr: c_ulong, size: usize) -> c_ulong {
    (dir << 30) | ((size as c_ulong) << 16) | ((b'A' as c_ulong) << 8) | nr
}
const IOC_NONE: c_ulong = 0;
const IOC_WRITE: c_ulong = 1;
const IOC_READ: c_ulong = 2;

const HW_REFINE: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x10, std::mem::size_of::<HwParams>());
const HW_PARAMS: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x11, std::mem::size_of::<HwParams>());
const SW_PARAMS: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x13, std::mem::size_of::<SwParams>());
const DELAY: c_ulong = ioc(IOC_READ, 0x21, std::mem::size_of::<c_long>());
const PREPARE: c_ulong = ioc(IOC_NONE, 0x40, 0);
const START: c_ulong = ioc(IOC_NONE, 0x42, 0);
const DROP: c_ulong = ioc(IOC_NONE, 0x43, 0);
const WRITEI_FRAMES: c_ulong = ioc(IOC_WRITE, 0x50, std::mem::size_of::<XferI>());
const READI_FRAMES: c_ulong = ioc(IOC_READ, 0x51, std::mem::size_of::<XferI>());

impl HwParams {
    fn any() -> Box<HwParams> {
        // SAFETY: plain-old-data struct, all-zero is a valid value.
        let mut p: Box<HwParams> = Box::new(unsafe { std::mem::zeroed() });
        for m in p.masks.iter_mut() {
            m.bits = [u32::MAX; 8];
        }
        for i in p.intervals.iter_mut() {
            *i = SndInterval { min: 0, max: u32::MAX, flags: 0 };
        }
        p.rmask = u32::MAX;
        p.cmask = 0;
        p.info = u32::MAX;
        p
    }
    fn set_mask(&mut self, param: usize, value: u32) {
        let m = &mut self.masks[param];
        m.bits = [0; 8];
        m.bits[(value / 32) as usize] = 1 << (value % 32);
    }
    fn iv(&mut self, param: usize) -> &mut SndInterval {
        &mut self.intervals[param - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL]
    }
    fn get(&self, param: usize) -> (u32, u32) {
        let i = &self.intervals[param - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
        (i.min, i.max)
    }
    fn set_range(&mut self, param: usize, min: u32, max: u32) {
        let i = self.iv(param);
        i.min = min;
        i.max = max;
        i.flags = 0b100; // integer
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Playback,
    Capture,
}

/// What a PCM device accepts (from `HW_REFINE`, nothing is configured).
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Caps {
    pub channels: (u32, u32),
    pub rate: (u32, u32),
}

pub struct Pcm {
    fd: c_int,
    pub dir: Direction,
    pub channels: u32,
    pub rate: u32,
    pub period: u32,
    pub buffer: u32,
    /// Playback: frames kept queued (the stream starts at this fill and the
    /// writer is woken one period below it). The hardware buffer is larger,
    /// so this can grow without reopening the device.
    target: std::sync::atomic::AtomicU32,
}

#[derive(Debug)]
#[allow(dead_code)]
pub enum XferError {
    /// Device busy / not enough room or data right now.
    Again,
    /// Underrun (playback) or overrun (capture); the PCM was re-prepared.
    Xrun,
    /// Device gone (unplugged) or other fatal error.
    Fatal(io::Error),
}

fn ioctl(fd: c_int, req: c_ulong, arg: *mut c_void) -> io::Result<()> {
    // SAFETY: arg points to a struct of the size encoded in `req`.
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn device_path(card: u32, device: u32, dir: Direction) -> String {
    let d = if dir == Direction::Playback { 'p' } else { 'c' };
    format!("/dev/snd/pcmC{card}D{device}{d}")
}

fn open_fd(card: u32, device: u32, dir: Direction) -> io::Result<c_int> {
    let path = CString::new(device_path(card, device, dir)).unwrap();
    // Non-blocking open so that a busy device fails instead of hanging.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Queries what a device supports without configuring it.
pub fn probe(card: u32, device: u32, dir: Direction) -> io::Result<Caps> {
    let fd = open_fd(card, device, dir)?;
    let mut p = HwParams::any();
    p.set_mask(SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    p.set_mask(SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    let r = ioctl(fd, HW_REFINE, &mut *p as *mut HwParams as *mut c_void);
    unsafe { libc::close(fd) };
    r?;
    Ok(Caps { channels: p.get(SNDRV_PCM_HW_PARAM_CHANNELS), rate: p.get(SNDRV_PCM_HW_PARAM_RATE) })
}

/// Checks whether an exact rate is accepted.
pub fn supports_rate(card: u32, device: u32, dir: Direction, channels: u32, rate: u32) -> bool {
    let Ok(fd) = open_fd(card, device, dir) else { return false };
    let mut p = HwParams::any();
    p.set_mask(SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    p.set_mask(SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    p.set_range(SNDRV_PCM_HW_PARAM_CHANNELS, channels, channels);
    p.set_range(SNDRV_PCM_HW_PARAM_RATE, rate, rate);
    let ok = ioctl(fd, HW_REFINE, &mut *p as *mut HwParams as *mut c_void).is_ok();
    unsafe { libc::close(fd) };
    ok
}

impl Pcm {
    /// Opens and configures a PCM: S16_LE interleaved, exact channels and
    /// rate, a period as close to `period_frames` as the device allows and a
    /// buffer of `periods` periods (at least 2).
    pub fn open(
        card: u32,
        device: u32,
        dir: Direction,
        channels: u32,
        rate: u32,
        period_frames: u32,
        periods: u32,
        blocking: bool,
    ) -> io::Result<Pcm> {
        let fd = open_fd(card, device, dir)?;
        let pcm = Pcm { fd, dir, channels, rate, period: 0, buffer: 0, target: std::sync::atomic::AtomicU32::new(0) };
        pcm.configure(channels, rate, period_frames, periods, blocking)
    }

    fn configure(mut self, channels: u32, rate: u32, period_frames: u32, periods: u32, blocking: bool) -> io::Result<Pcm> {
        let periods = periods.max(2);
        let try_params = |period_min: u32, period_max: u32, per_min: u32, per_max: u32| -> io::Result<Box<HwParams>> {
            let mut p = HwParams::any();
            p.set_mask(SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
            p.set_mask(SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
            p.set_mask(SNDRV_PCM_HW_PARAM_SUBFORMAT, SNDRV_PCM_SUBFORMAT_STD);
            p.set_range(SNDRV_PCM_HW_PARAM_SAMPLE_BITS, 16, 16);
            p.set_range(SNDRV_PCM_HW_PARAM_FRAME_BITS, 16 * channels, 16 * channels);
            p.set_range(SNDRV_PCM_HW_PARAM_CHANNELS, channels, channels);
            p.set_range(SNDRV_PCM_HW_PARAM_RATE, rate, rate);
            p.set_range(SNDRV_PCM_HW_PARAM_PERIOD_SIZE, period_min, period_max);
            p.set_range(SNDRV_PCM_HW_PARAM_PERIODS, per_min, per_max);
            // The kernel picks the smallest values left in each range.
            ioctl(self.fd, HW_PARAMS, &mut *p as *mut HwParams as *mut c_void)?;
            Ok(p)
        };
        // Playback: a hardware buffer four times the wanted fill (room to
        // raise the fill after underruns). Exact request first, then
        // progressively looser.
        let roomy = if self.dir == Direction::Playback { (periods * 4).max(12) } else { periods };
        let p = try_params(period_frames, period_frames, roomy, roomy)
            .or_else(|_| try_params(period_frames, period_frames, periods, periods))
            .or_else(|_| try_params(period_frames, period_frames * 4, periods, periods + 2))
            .or_else(|_| try_params(period_frames / 2, period_frames * 8, 2, 8))
            .or_else(|_| try_params(16, 8192, 2, 32))?;
        self.channels = channels;
        self.rate = rate;
        self.period = p.get(SNDRV_PCM_HW_PARAM_PERIOD_SIZE).0;
        self.buffer = p.get(SNDRV_PCM_HW_PARAM_BUFFER_SIZE).0;

        let target = (periods * self.period).min(self.buffer).max(self.period.min(self.buffer));
        self.target.store(target, std::sync::atomic::Ordering::Relaxed);
        self.apply_sw()?;

        if blocking {
            unsafe {
                let fl = libc::fcntl(self.fd, libc::F_GETFL);
                libc::fcntl(self.fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
            }
        }
        ioctl(self.fd, PREPARE, std::ptr::null_mut())?;
        if self.dir == Direction::Capture {
            ioctl(self.fd, START, std::ptr::null_mut())?;
        }
        Ok(self)
    }

    /// Software parameters for the current fill target.
    fn apply_sw(&self) -> io::Result<()> {
        let target = self.target.load(std::sync::atomic::Ordering::Relaxed);
        // SAFETY: plain-old-data struct.
        let mut sw: SwParams = unsafe { std::mem::zeroed() };
        sw.tstamp_mode = 0;
        sw.period_step = 1;
        sw.xfer_align = 1;
        match self.dir {
            Direction::Playback => {
                // Writable again once the fill is a period under the target.
                sw.avail_min = (self.buffer - target + self.period).clamp(1, self.buffer) as c_ulong;
                // Start only with the whole target queued: a USB output
                // started on a single period underruns at once.
                sw.start_threshold = target as c_ulong;
            }
            Direction::Capture => {
                sw.avail_min = self.period as c_ulong;
                sw.start_threshold = 1;
            }
        }
        sw.stop_threshold = self.buffer as c_ulong;
        sw.silence_threshold = 0;
        sw.silence_size = 0;
        sw.boundary = boundary(self.buffer);
        ioctl(self.fd, SW_PARAMS, &mut sw as *mut SwParams as *mut c_void)
    }

    /// Playback fill target, in frames.
    pub fn target(&self) -> u32 {
        self.target.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Raises the playback fill target by one period, if the hardware
    /// buffer has room. Returns the new target.
    pub fn raise_target(&self) -> Option<u32> {
        let t = self.target();
        let new = (t + self.period).min(self.buffer);
        if new == t {
            return None;
        }
        self.target.store(new, std::sync::atomic::Ordering::Relaxed);
        if self.apply_sw().is_err() {
            self.target.store(t, std::sync::atomic::Ordering::Relaxed);
            let _ = self.apply_sw();
            return None;
        }
        Some(new)
    }

    /// Playback: queues silence up to the fill target, which starts the
    /// stream. Call on a freshly prepared PCM.
    pub fn prefill(&self) {
        if self.dir != Direction::Playback {
            return;
        }
        let zeros = [0i16; 1024];
        let ch = self.channels.max(1) as usize;
        let mut left = self.target() as usize;
        while left > 0 {
            let n = left.min(zeros.len() / ch);
            let mut x = XferI { result: 0, buf: zeros.as_ptr() as *mut c_void, frames: n as c_ulong };
            if ioctl(self.fd, WRITEI_FRAMES, &mut x as *mut XferI as *mut c_void).is_err() || x.result <= 0 {
                return;
            }
            left = left.saturating_sub(x.result as usize);
        }
    }

    /// After an underrun: prepare again and queue the target of silence.
    pub fn recover(&self) -> io::Result<()> {
        self.prepare()?;
        self.prefill();
        Ok(())
    }

    pub fn fd(&self) -> c_int {
        self.fd
    }

    pub fn prepare(&self) -> io::Result<()> {
        ioctl(self.fd, PREPARE, std::ptr::null_mut())?;
        if self.dir == Direction::Capture {
            ioctl(self.fd, START, std::ptr::null_mut())?;
        }
        Ok(())
    }

    /// Frames queued between the application and the speaker (playback), or
    /// captured but not read yet (capture).
    pub fn delay(&self) -> Option<i64> {
        let mut d: c_long = 0;
        ioctl(self.fd, DELAY, &mut d as *mut c_long as *mut c_void).ok()?;
        Some(d as i64)
    }

    fn xfer(&self, req: c_ulong, buf: *mut c_void, frames: usize) -> Result<usize, XferError> {
        let mut x = XferI { result: 0, buf, frames: frames as c_ulong };
        match ioctl(self.fd, req, &mut x as *mut XferI as *mut c_void) {
            Ok(()) => Ok(x.result.max(0) as usize),
            Err(e) => match e.raw_os_error() {
                Some(libc::EAGAIN) => Err(XferError::Again),
                Some(libc::EPIPE) | Some(libc::ESTRPIPE) => {
                    self.recover().map_err(XferError::Fatal)?;
                    Err(XferError::Xrun)
                }
                Some(libc::EINTR) => Err(XferError::Again),
                _ => Err(XferError::Fatal(e)),
            },
        }
    }

    /// Writes interleaved frames. Blocking PCMs wait for room.
    pub fn write(&self, samples: &[i16]) -> Result<usize, XferError> {
        let frames = samples.len() / self.channels as usize;
        self.xfer(WRITEI_FRAMES, samples.as_ptr() as *mut c_void, frames)
    }

    /// Reads up to `out.len() / channels` frames (non-blocking PCMs return
    /// what is available).
    pub fn read(&self, out: &mut [i16]) -> Result<usize, XferError> {
        let frames = out.len() / self.channels as usize;
        self.xfer(READI_FRAMES, out.as_mut_ptr() as *mut c_void, frames)
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        unsafe {
            libc::ioctl(self.fd, DROP as _, std::ptr::null_mut::<c_void>());
            libc::close(self.fd);
        }
    }
}

/// Same rule as alsa-lib: the largest buffer_size * 2^n that fits in a long.
fn boundary(buffer: u32) -> c_ulong {
    let limit = (c_long::MAX as c_ulong) - buffer as c_ulong;
    let mut b = buffer.max(1) as c_ulong;
    while b * 2 <= limit {
        b *= 2;
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_kernel_abi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<HwParams>(), 608);
            assert_eq!(std::mem::size_of::<SwParams>(), 136);
            assert_eq!(std::mem::size_of::<XferI>(), 24);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(std::mem::size_of::<HwParams>(), 604);
            assert_eq!(std::mem::size_of::<SwParams>(), 104);
            assert_eq!(std::mem::size_of::<XferI>(), 12);
        }
    }

    #[test]
    fn ioctl_numbers() {
        // Values from <sound/asound.h> on x86_64 / aarch64.
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(HW_PARAMS, 0xc2604111);
            assert_eq!(SW_PARAMS, 0xc0884113);
            assert_eq!(WRITEI_FRAMES, 0x40184150);
            assert_eq!(READI_FRAMES, 0x80184151);
            assert_eq!(DELAY, 0x80084121);
        }
        assert_eq!(PREPARE, 0x4140);
    }

    #[test]
    fn boundary_is_power_of_two_multiple() {
        let b = boundary(240);
        assert_eq!(b % 240, 0);
        assert!((b / 240).is_power_of_two());
    }
}
