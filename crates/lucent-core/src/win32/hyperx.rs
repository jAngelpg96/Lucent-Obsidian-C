//! HyperX Cloud Flight Wireless battery, asked to its 2.4 GHz dongle: Windows lists no charge for it (it is not a
//! Bluetooth device). One read-only question (`21 FF 05`) on the vendor collection; the answer carries the battery
//! voltage. Nothing is ever written to the headset's settings. A headset that is off does not answer.

use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Devices::HumanInterfaceDevice::HIDP_CAPS;
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile};
use windows::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

use super::hidpp::{HidBattery, collections};

/// The dongles of this model (Kingston's, then HP's). The Cloud Flight S and 2 speak otherwise.
const DONGLES: [&str; 3] = ["vid_0951&pid_16c4", "vid_0951&pid_1723", "vid_03f0&pid_0e90"];
const ASK: [u8; 3] = [0x21, 0xFF, 0x05];
const REPORT: usize = 20;
/// No answer in this time: the headset is off.
const ANSWER: Duration = Duration::from_secs(2);
/// What a reader waits for; a slower answer shows at the next reading.
const PATIENCE: Duration = Duration::from_millis(500);
/// Above this the cable is charging it, and the voltage tells nothing about the charge.
const CHARGING_MV: u16 = 4107;

/// Millivolts -> %, on the steps measured for this headset by kondinskis/hyperx-cloud-flight (MIT).
fn percent(mv: u16) -> u8 {
    const CURVE: [(u16, u8); 11] =
        [(3400, 0), (3584, 10), (3704, 20), (3744, 30), (3764, 40), (3784, 50), (3804, 60), (3840, 70), (3890, 80), (3940, 90), (3970, 100)];
    let mv = mv.clamp(CURVE[0].0, CURVE[CURVE.len() - 1].0);
    let i = CURVE.iter().position(|&(v, _)| mv <= v).unwrap_or(0).max(1);
    let ((v0, p0), (v1, p1)) = (CURVE[i - 1], CURVE[i]);
    (p0 as f32 + (mv - v0) as f32 / (v1 - v0) as f32 * (p1 - p0) as f32).round() as u8
}

/// A report -> the charge, None inside while charging. None for any other report (buttons, another program's answer).
fn parse(r: &[u8]) -> Option<Option<u8>> {
    if r.len() < 5 || r[..3] != ASK {
        return None;
    }
    let mv = u16::from_be_bytes([r[3], r[4]]);
    (2500..=5000).contains(&mv).then(|| (mv <= CHARGING_MV).then(|| percent(mv)))
}

fn is_battery_collection(caps: &HIDP_CAPS) -> bool {
    matches!(caps.UsagePage, 0xFF53 | 0xFF90)
        && caps.Usage == 0x0303
        && caps.OutputReportByteLength as usize == REPORT
        && caps.InputReportByteLength as usize == REPORT
}

struct Handles(HANDLE, HANDLE);
impl Drop for Handles {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.1);
            let _ = CloseHandle(self.0);
        }
    }
}

impl Handles {
    /// Wait for the operation just started, until `end`: the bytes moved. Past it the operation is cancelled, and over
    /// before this returns (Windows writes to its buffers until then).
    unsafe fn finish(&self, started: windows::core::Result<()>, ov: &OVERLAPPED, end: Instant) -> Option<usize> {
        unsafe {
            if started.is_err_and(|e| e.code() != ERROR_IO_PENDING.to_hresult()) {
                return None;
            }
            let mut n = 0u32;
            let left = end.saturating_duration_since(Instant::now()).as_millis() as u32;
            if WaitForSingleObject(self.1, left) != WAIT_OBJECT_0 {
                let _ = CancelIo(self.0);
                let _ = GetOverlappedResult(self.0, ov, &mut n, true);
                return None;
            }
            GetOverlappedResult(self.0, ov, &mut n, false).ok().map(|()| n as usize)
        }
    }
}

fn ask(path: &[u16]) -> Option<Option<u8>> {
    let end = Instant::now() + ANSWER;
    unsafe {
        let h = CreateFileW(PCWSTR(path.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None).ok()?;
        let Ok(event) = CreateEventW(None, true, false, PCWSTR::null()) else {
            let _ = CloseHandle(h);
            return None;
        };
        let dev = Handles(h, event);
        let mut out = [0u8; REPORT];
        out[..3].copy_from_slice(&ASK);
        let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
        let started = WriteFile(h, Some(&out), None, Some(&mut ov));
        dev.finish(started, &ov, end)?;
        while Instant::now() < end {
            let mut buf = [0u8; REPORT];
            let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
            let started = ReadFile(h, Some(&mut buf), None, Some(&mut ov));
            let n = dev.finish(started, &ov, end)?;
            if let Some(level) = parse(&buf[..n.min(REPORT)]) {
                return Some(level);
            }
        }
    }
    None
}

fn read() -> Vec<HidBattery> {
    collections(&DONGLES, is_battery_collection)
        .iter()
        .filter_map(|p| ask(p))
        .map(|level| HidBattery { name: "HyperX Cloud Flight".into(), kind: "audio", battery: level, charging: level.is_none(), about: true })
        .collect()
}

/// The headset when it is on. Asked on a thread of its own: one that is off takes `ANSWER` to tell, and the other
/// widgets' readings must not wait for it.
pub fn batteries() -> Vec<HidBattery> {
    static STATE: Mutex<(bool, Vec<HidBattery>)> = Mutex::new((false, Vec::new()));
    let lock = || STATE.lock().unwrap_or_else(|e| e.into_inner());
    let busy = std::mem::replace(&mut lock().0, true);
    if !busy {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("lucent-hyperx".into()).spawn(move || {
            let found = read();
            *STATE.lock().unwrap_or_else(|e| e.into_inner()) = (false, found);
            let _ = tx.send(());
        });
        match spawned {
            Ok(_) => drop(rx.recv_timeout(PATIENCE)),
            Err(_) => lock().0 = false,
        }
    }
    lock().1.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(mv: u16) -> [u8; REPORT] {
        let mut r = [0u8; REPORT];
        r[..3].copy_from_slice(&ASK);
        r[3..5].copy_from_slice(&mv.to_be_bytes());
        r
    }

    #[test]
    fn the_voltage_reads_as_a_charge() {
        assert_eq!(parse(&report(3000)), Some(Some(0)));
        assert_eq!(parse(&report(3784)), Some(Some(50)));
        assert_eq!(parse(&report(3958)), Some(Some(96)));
        assert_eq!(parse(&report(4107)), Some(Some(100)));
        assert_eq!(parse(&report(4150)), Some(None), "charging");
        assert!((3300..4100).all(|mv| percent(mv) <= percent(mv + 1)), "never falls as the voltage rises");
    }

    #[test]
    fn other_reports_are_skipped() {
        assert_eq!(parse(&[0x64, 0x01]), None);
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&report(0)), None);
        let mut other = report(3800);
        other[2] = 0x06;
        assert_eq!(parse(&other), None);
    }

    #[test]
    fn only_the_battery_collection_is_asked() {
        let caps = |page, usage, len| HIDP_CAPS { UsagePage: page, Usage: usage, OutputReportByteLength: len, InputReportByteLength: len, ..Default::default() };
        assert!(is_battery_collection(&caps(0xFF90, 0x0303, 20)));
        assert!(!is_battery_collection(&caps(0xFF00, 0x0001, 64)));
        assert!(!is_battery_collection(&caps(0xFF90, 0x0303, 64)));
    }

    #[test]
    fn no_headset_is_no_device() {
        assert!(batteries().iter().all(|b| b.kind == "audio"));
    }
}
