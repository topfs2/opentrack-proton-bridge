#![allow(non_snake_case)]
//! Clean-room, zero-executable Windows/Wine `NPClient64.dll` & `FreeTrackClient64.dll`
//! bridge for OpenTrack UDP.
//!
//! Runs directly inside the flight simulator's Wine/Proton process—no helper `.exe`
//! and no background threads required. Inside `NP_GetData` / `FTGetData`, drains a
//! non-blocking UDP socket (`127.0.0.1:4242` by default, configurable via
//! `OPENTRACK_UDP_BIND` and `OPENTRACK_UDP_PORT`) expecting standard 48-byte
//! `6 × f64` LE OpenTrack UDP packets.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Mutex;
use std::time::Instant;

const OPENTRACK_DEFAULT_PORT: u16 = 4242;
const OPENTRACK_UDP_SIZE: usize = 48;
const NP_OK: i32 = 0;
const NP_ERR_INVALID_ARG: i32 = 2;
const NP_VERSION_5_0: u16 = 0x0500;
const TRACKIR_MAX_VAL: f32 = 16383.0;

/// Standard TrackIR signature struct (`200 + 200` bytes).
#[repr(C)]
pub struct TrackIrSignature {
    pub dll_signature: [u8; 200],
    pub app_signature: [u8; 200],
}

/// Standard TrackIR 6DOF data struct returned by `NP_GetData` (68 bytes).
#[repr(C)]
pub struct TrackIrData {
    pub np_status: u16,
    pub frame_signature: u16,
    pub np_io_data: u32,
    pub roll: f32,
    pub pitch: f32,
    pub yaw: f32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub raw_x: f32,
    pub raw_y: f32,
    pub raw_z: f32,
    pub delta_x: f32,
    pub delta_y: f32,
    pub delta_z: f32,
    pub smooth_x: f32,
    pub smooth_y: f32,
    pub smooth_z: f32,
}

const _: () = assert!(core::mem::size_of::<TrackIrData>() == 68);
const _: () = assert!(core::mem::size_of::<TrackIrSignature>() == 400);

/// Standard FreeTrack 6DOF data struct returned by `FTGetData` (92 bytes).
///
/// Angles are in **radians** and translations in **millimeters** (standard FreeTrack ABI).
#[repr(C)]
pub struct FreeTrackData {
    pub data_id: u32,
    pub cam_width: i32,
    pub cam_height: i32,
    pub yaw: f32,
    pub pitch: f32,
    pub roll: f32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub raw_yaw: f32,
    pub raw_pitch: f32,
    pub raw_roll: f32,
    pub raw_x: f32,
    pub raw_y: f32,
    pub raw_z: f32,
    pub x1: f32,
    pub y1: f32,
    pub x2: f32,
    pub y2: f32,
    pub x3: f32,
    pub y3: f32,
    pub x4: f32,
    pub y4: f32,
}

const _: () = assert!(core::mem::size_of::<FreeTrackData>() == 92);

struct BridgeState {
    /// Non-blocking UDP socket for OpenTrack 48-byte `6 × f64` LE packets (`127.0.0.1:4242`).
    socket: Option<UdpSocket>,
    last_bind_attempt: Option<Instant>,
    transmitting: bool,
    cipher_key: Option<[u8; 8]>,
    frame_sig: u16,
    data_id: u32,
    ft_poll_count: u32,
    last_pose: [f64; 6],
}

impl BridgeState {
    const fn new() -> Self {
        Self {
            socket: None,
            last_bind_attempt: None,
            transmitting: false,
            cipher_key: None,
            frame_sig: 0,
            data_id: 0,
            ft_poll_count: 0,
            last_pose: [0.0; 6],
        }
    }

    fn load_cipher_key(&mut self, profile_id: u16) {
        let path = std::env::var("NPCLIENT_KEYS_PATH")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "C:\\opentrack-proton-bridge\\np_keys.csv".to_owned());
        let Ok(bytes) = std::fs::read(path) else {
            self.cipher_key = None;
            return;
        };
        let text = String::from_utf8_lossy(&bytes);
        self.cipher_key = parse_cipher_key(&text, profile_id);
    }

    fn ensure_socket(&mut self) {
        if !self.transmitting || self.socket.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_bind_attempt
            && now.saturating_duration_since(prev).as_millis() < 1000
        {
            return;
        }
        self.last_bind_attempt = Some(now);

        let port = std::env::var("OPENTRACK_UDP_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&p| p != 0)
            .unwrap_or(OPENTRACK_DEFAULT_PORT);

        let bind_ip = std::env::var("OPENTRACK_UDP_BIND")
            .ok()
            .and_then(|s| s.parse::<Ipv4Addr>().ok())
            .unwrap_or(Ipv4Addr::LOCALHOST);

        let addr = SocketAddr::V4(SocketAddrV4::new(bind_ip, port));
        if let Ok(sock) = UdpSocket::bind(addr)
            && sock.set_nonblocking(true).is_ok()
        {
            self.last_bind_attempt = None;
            self.socket = Some(sock);
        }
    }

    fn drain_udp(&mut self) {
        if !self.transmitting {
            return;
        }
        self.ensure_socket();

        let Some(ref sock) = self.socket else {
            return;
        };

        let mut buf = [0u8; 128];
        let mut got_new = false;
        for _ in 0..1024 {
            match sock.recv_from(&mut buf) {
                Ok((len, _src)) => {
                    if len == OPENTRACK_UDP_SIZE
                        && let Some(pose) = decode_opentrack_udp(&buf[..len])
                    {
                        self.last_pose = pose;
                        got_new = true;
                    }
                }
                // On Windows/Wine, oversized UDP datagrams return WSAEMSGSIZE (10040);
                // discard them and keep draining any queued 48-byte packets this frame.
                Err(err) if err.raw_os_error() == Some(10040) => continue,
                Err(_) => break,
            }
        }

        if got_new {
            self.frame_sig = self.frame_sig.wrapping_add(1);
            if self.frame_sig == 0 {
                self.frame_sig = 1;
            }
            self.data_id = self.data_id.wrapping_add(1);
            if self.data_id == 0 {
                self.data_id = 1;
            }
        }
    }
}

fn strip_hex_prefix(s: &str) -> &str {
    s.strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s)
}

/// Parses a TrackIR Enhanced Mode cipher key for `profile_id` from either:
/// 1. OpenTrack `facetracknoir supported games.csv` (8 semicolon-separated columns).
/// 2. Simple 3-column CSV: `<profile_id>,<c1_hex_u32>,<c2_hex_u32>`
fn parse_cipher_key(text: &str, profile_id: u16) -> Option<[u8; 8]> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.contains(';') {
            // OpenTrack `facetracknoir supported games.csv` (8 semicolon columns):
            // `0:No;1:Game Name;2:Protocol;3:Supported since;4:Verified;5:By;6:INTERNATIONAL_ID;7:FTN_ID`
            // Checked before `,` because game names may contain commas.
            let mut cols = trimmed.split(';');
            let Some(since) = cols.nth(3) else { continue };
            let Some(id_s) = cols.nth(2) else { continue };
            let Some(hex_s) = cols.next() else { continue };
            if id_s.trim().parse::<u16>().ok() == Some(profile_id) {
                if since.trim().eq_ignore_ascii_case("V160") {
                    return None;
                }
                let hex_key = hex_s.trim();
                if hex_key.is_ascii()
                    && hex_key.len() == 22
                    && let (Ok(c1), Ok(c2)) = (
                        u32::from_str_radix(&hex_key[4..12], 16),
                        u32::from_str_radix(&hex_key[12..20], 16),
                    )
                {
                    if c1 == 0 && c2 == 0 {
                        return None;
                    }
                    let mut key = [0u8; 8];
                    key[0..4].copy_from_slice(&c1.to_le_bytes());
                    key[4..8].copy_from_slice(&c2.to_le_bytes());
                    return Some(key);
                }
            }
        } else if trimmed.contains(',') {
            let mut cols = trimmed.split(',');
            let Some(id_s) = cols.next() else { continue };
            let Some(k1_s) = cols.next() else { continue };
            let Some(k2_s) = cols.next() else { continue };
            if id_s.trim().parse::<u16>().ok() == Some(profile_id)
                && let (Ok(c1), Ok(c2)) = (
                    u32::from_str_radix(strip_hex_prefix(k1_s.trim()), 16),
                    u32::from_str_radix(strip_hex_prefix(k2_s.trim()), 16),
                )
            {
                if c1 == 0 && c2 == 0 {
                    return None;
                }
                let mut key = [0u8; 8];
                key[0..4].copy_from_slice(&c1.to_le_bytes());
                key[4..8].copy_from_slice(&c2.to_le_bytes());
                return Some(key);
            }
        }
    }
    None
}

/// Decodes a 48-byte `6 × f64` LE OpenTrack UDP packet into `[x_cm, y_cm, z_cm, yaw_deg, pitch_deg, roll_deg]`.
fn decode_opentrack_udp(buf: &[u8]) -> Option<[f64; 6]> {
    if buf.len() != OPENTRACK_UDP_SIZE {
        return None;
    }
    let mut pose = [0.0_f64; 6];
    for (i, slot) in pose.iter_mut().enumerate() {
        let off = i * 8;
        let v = f64::from_le_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
            buf[off + 4],
            buf[off + 5],
            buf[off + 6],
            buf[off + 7],
        ]);
        if !v.is_finite() {
            return None;
        }
        *slot = v;
    }
    // OpenTrack's 48-byte UDP output uses OpenTrack's internal `headpose` sign convention,
    // where `freetrack::pose()` maps:
    //   (tx, ty, tz, yaw, pitch, roll) = (+X, +Y, +Z, -Yaw, -Pitch, +Roll)
    // Normalize X so `NP_GetData` and `FTGetData` apply `-X, -Yaw, -Pitch` consistently.
    Some([-pose[0], pose[1], pose[2], pose[3], pose[4], pose[5]])
}

static STATE: Mutex<BridgeState> = Mutex::new(BridgeState::new());

fn deg_to_tir(deg: f64) -> f32 {
    if !deg.is_finite() {
        return 0.0;
    }
    ((deg as f32) * (TRACKIR_MAX_VAL / 180.0)).clamp(-TRACKIR_MAX_VAL, TRACKIR_MAX_VAL)
}

fn cm_to_tir(cm: f64) -> f32 {
    if !cm.is_finite() {
        return 0.0;
    }
    ((cm as f32) * (TRACKIR_MAX_VAL / 50.0)).clamp(-TRACKIR_MAX_VAL, TRACKIR_MAX_VAL)
}

fn copy_c_str(dst: &mut [u8; 200], src: &[u8]) {
    dst.fill(0);
    let len = src.len().min(dst.len() - 1);
    dst[..len].copy_from_slice(&src[..len]);
}

/// # Safety
/// `sig` must be either null or a valid writable pointer to a `TrackIrSignature`
/// (may be unaligned).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NP_GetSignature(sig: *mut TrackIrSignature) -> i32 {
    if sig.is_null() {
        return NP_ERR_INVALID_ARG;
    }
    let mut out = TrackIrSignature {
        dll_signature: [0u8; 200],
        app_signature: [0u8; 200],
    };
    copy_c_str(
        &mut out.dll_signature,
        b"precise head tracking\n put your head into the game\n now go look around\n\n Copyright EyeControl Technologies",
    );
    copy_c_str(
        &mut out.app_signature,
        b"hardware camera\n software processing data\n track user movement\n\n Copyright EyeControl Technologies",
    );
    // SAFETY: Caller provides a valid writable pointer to `TrackIrSignature`.
    unsafe {
        core::ptr::write_unaligned(sig, out);
    }
    NP_OK
}

/// # Safety
/// `version` must be either null or a valid writable pointer to a `u16` (may be unaligned).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NP_QueryVersion(version: *mut u16) -> i32 {
    if version.is_null() {
        return NP_ERR_INVALID_ARG;
    }
    // SAFETY: Caller provides a valid writable pointer to `u16`.
    unsafe {
        core::ptr::write_unaligned(version, NP_VERSION_5_0);
    }
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_RegisterWindowHandle(_hwnd: *mut core::ffi::c_void) -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_UnregisterWindowHandle() -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_RegisterProgramProfileID(profile_id: u16) -> i32 {
    if let Ok(mut st) = STATE.lock() {
        st.load_cipher_key(profile_id);
    }
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_RequestData(_data_fields: u16) -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_StartCursor() -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_StopCursor() -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_ReCenter() -> i32 {
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_StartDataTransmission() -> i32 {
    if let Ok(mut st) = STATE.lock() {
        st.transmitting = true;
        st.ensure_socket();
    }
    NP_OK
}

#[unsafe(no_mangle)]
pub extern "system" fn NP_StopDataTransmission() -> i32 {
    if let Ok(mut st) = STATE.lock() {
        st.transmitting = false;
        st.socket = None;
        st.last_bind_attempt = None;
    }
    NP_OK
}

/// TrackIR 5 checksum (signed 16-bit SuperFastHash variant) computed over `TrackIrData`
/// with `np_io_data = 0` before applying Enhanced Mode encryption.
fn tir5_cksum(buf: &[u8]) -> u32 {
    if buf.is_empty() {
        return 0;
    }
    let mut c: i32 = buf.len() as i32;
    let (chunks, rem) = buf.as_chunks::<4>();
    for chunk in chunks {
        let a0 = i32::from(i16::from_le_bytes([chunk[0], chunk[1]]));
        let mut a2 = i32::from(i16::from_le_bytes([chunk[2], chunk[3]]));
        c = c.wrapping_add(a0);
        a2 ^= c.wrapping_shl(5);
        a2 = a2.wrapping_shl(11);
        c ^= a2;
        c = c.wrapping_add(c >> 11);
    }
    let tail = match rem.len() {
        3 => {
            let a0 = i32::from(i16::from_le_bytes([rem[0], rem[1]]));
            let mut a2 = i32::from(rem[2] as i8);
            c = c.wrapping_add(a0);
            a2 = a2.wrapping_shl(2) ^ c;
            c ^= a2.wrapping_shl(16);
            c >> 11
        }
        2 => {
            let a2 = i32::from(i16::from_le_bytes([rem[0], rem[1]]));
            c = c.wrapping_add(a2);
            c ^= c.wrapping_shl(11);
            c >> 17
        }
        1 => {
            let a2 = i32::from(rem[0] as i8);
            c = c.wrapping_add(a2);
            c ^= c.wrapping_shl(10);
            c >> 1
        }
        _ => 0,
    };
    if !rem.is_empty() {
        c = c.wrapping_add(tail);
    }

    c ^= c.wrapping_shl(3);
    c = c.wrapping_add(c >> 5);
    c ^= c.wrapping_shl(4);
    c = c.wrapping_add(c >> 17);
    c ^= c.wrapping_shl(25);
    c = c.wrapping_add(c >> 6);
    c as u32
}

/// Standard TrackIR Enhanced Mode reverse byte-stream XOR cipher.
fn apply_enhanced_cipher(buf: &mut [u8], key: &[u8; 8]) {
    let mut table_ptr: usize = 0;
    let mut var: u8 = 0x88;
    let mut size = buf.len();
    while size != 0 {
        size -= 1;
        let tmp = buf[size];
        buf[size] = tmp ^ key[table_ptr] ^ var;
        var = var.wrapping_add((size as u8).wrapping_add(tmp));
        table_ptr += 1;
        if table_ptr >= key.len() {
            table_ptr -= key.len();
        }
    }
}

fn build_trackir_bytes(
    transmitting: bool,
    frame_sig: u16,
    pose: [f64; 6],
    cipher_key: Option<[u8; 8]>,
) -> [u8; core::mem::size_of::<TrackIrData>()] {
    let out = TrackIrData {
        np_status: if transmitting { 0 } else { 1 }, // 0=REMOTEACTIVE, 1=REMOTEDISABLED
        frame_signature: frame_sig,
        np_io_data: 0,
        roll: deg_to_tir(pose[5]),
        pitch: deg_to_tir(-pose[4]),
        yaw: deg_to_tir(-pose[3]),
        x: cm_to_tir(-pose[0]),
        y: cm_to_tir(pose[1]),
        z: cm_to_tir(pose[2]),
        raw_x: 0.0,
        raw_y: 0.0,
        raw_z: 0.0,
        delta_x: 0.0,
        delta_y: 0.0,
        delta_z: 0.0,
        smooth_x: 0.0,
        smooth_y: 0.0,
        smooth_z: 0.0,
    };

    let mut bytes = [0u8; core::mem::size_of::<TrackIrData>()];
    // SAFETY: `out` is an initialized `#[repr(C)]` 68-byte struct with no padding.
    unsafe {
        core::ptr::copy_nonoverlapping(
            core::ptr::from_ref(&out).cast::<u8>(),
            bytes.as_mut_ptr(),
            bytes.len(),
        );
    }
    let checksum = tir5_cksum(&bytes);
    bytes[4..8].copy_from_slice(&checksum.to_le_bytes());

    if let Some(key) = cipher_key {
        apply_enhanced_cipher(&mut bytes, &key);
    }
    bytes
}

/// # Safety
/// `data` must be either null or a valid writable pointer to a `TrackIrData` (may be unaligned).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn NP_GetData(data: *mut TrackIrData) -> i32 {
    if data.is_null() {
        return NP_ERR_INVALID_ARG;
    }
    let (transmitting, frame_sig, pose, cipher_key) = match STATE.lock() {
        Ok(mut st) => {
            if st.transmitting {
                st.drain_udp();
            }
            (st.transmitting, st.frame_sig, st.last_pose, st.cipher_key)
        }
        Err(_) => (false, 0, [0.0; 6], None),
    };

    let bytes = build_trackir_bytes(transmitting, frame_sig, pose, cipher_key);
    // SAFETY: Caller provides a valid writable pointer to `TrackIrData` (68 bytes).
    unsafe {
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast::<u8>(), bytes.len());
    }
    NP_OK
}

// ---------------------------------------------------------------------------
// FreeTrack 64-bit C ABI (`FreeTrackClient64.dll`, unencrypted)
// ---------------------------------------------------------------------------

const FT_DLL_VERSION: &[u8] = b"2.2.0.0\0";
const FT_PROVIDER: &[u8] = b"OpenTrack\0";

/// Returns the FreeTrack DLL version string (`"2.2.0.0"`).
#[unsafe(no_mangle)]
pub extern "system" fn FTGetDllVersion() -> *const u8 {
    FT_DLL_VERSION.as_ptr()
}

/// Returns the FreeTrack provider name (`"OpenTrack"`).
#[unsafe(no_mangle)]
pub extern "system" fn FTProvider() -> *const u8 {
    FT_PROVIDER.as_ptr()
}

/// Windows DLL entry point: releases the UDP socket cleanly on dynamic `FreeLibrary` unload.
/// Skips cleanup when `reserved != NULL` (process termination) and uses `try_lock()` to
/// avoid OS loader-lock deadlocks.
#[unsafe(no_mangle)]
pub extern "system" fn DllMain(
    _hinst: *mut core::ffi::c_void,
    reason: u32,
    reserved: *mut core::ffi::c_void,
) -> i32 {
    const DLL_PROCESS_DETACH: u32 = 0;
    if reason == DLL_PROCESS_DETACH
        && reserved.is_null()
        && let Ok(mut st) = STATE.try_lock()
    {
        st.transmitting = false;
        st.socket = None;
        st.last_bind_attempt = None;
    }
    1
}

/// Called by FreeTrack-compatible games to report their game ID or title.
///
/// Intentionally a safe no-op: some games pass an integer ID (not a pointer) per the
/// FreeTrack 2.2 C header (`void FTReportName(int)`), so dereferencing would segfault.
#[unsafe(no_mangle)]
pub extern "system" fn FTReportName(_name: usize) {}

fn build_freetrack_data(data_id: u32, pose: [f64; 6]) -> FreeTrackData {
    let deg_to_rad = |d: f64| -> f32 {
        let r = d.to_radians() as f32;
        if r.is_finite() { r } else { 0.0 }
    };
    let cm_to_mm = |c: f64| -> f32 {
        let mm = (c * 10.0) as f32;
        if mm.is_finite() { mm } else { 0.0 }
    };
    let yaw = deg_to_rad(-pose[3]);
    let pitch = deg_to_rad(-pose[4]);
    let roll = deg_to_rad(pose[5]);
    let x = cm_to_mm(-pose[0]);
    let y = cm_to_mm(pose[1]);
    let z = cm_to_mm(pose[2]);

    FreeTrackData {
        data_id,
        cam_width: 640,
        cam_height: 480,
        yaw,
        pitch,
        roll,
        x,
        y,
        z,
        raw_yaw: yaw,
        raw_pitch: pitch,
        raw_roll: roll,
        raw_x: x,
        raw_y: y,
        raw_z: z,
        x1: 0.0,
        y1: 0.0,
        x2: 0.0,
        y2: 0.0,
        x3: 0.0,
        y3: 0.0,
        x4: 0.0,
        y4: 0.0,
    }
}

/// Populates unencrypted 6DOF head-tracking data (radians + millimeters) for FreeTrack games.
/// Returns `1` (true) on success, `0` (false) if `data` is null.
///
/// # Safety
/// `data` must be either null or a valid writable pointer to a `FreeTrackData` (may be unaligned).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn FTGetData(data: *mut FreeTrackData) -> i32 {
    if data.is_null() {
        return 0;
    }
    let (data_id, pose) = match STATE.lock() {
        Ok(mut st) => {
            st.ft_poll_count = st.ft_poll_count.saturating_add(1);
            // Defer binding the UDP socket until the 2nd poll so a single startup probe
            // by a game that subsequently uses NPClient64.dll does not steal the port.
            if st.ft_poll_count >= 2 {
                st.transmitting = true;
                st.drain_udp();
            }
            (st.data_id, st.last_pose)
        }
        Err(_) => (0, [0.0; 6]),
    };

    let out = build_freetrack_data(data_id, pose);

    // SAFETY: Caller provides a valid writable pointer to `FreeTrackData`.
    unsafe {
        core::ptr::write_unaligned(data, out);
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_valid_opentrack_udp_and_rejects_nan() {
        let vals = [1.5_f64, -2.0, 3.25, 45.0, -10.0, 5.5];
        let mut buf = [0u8; OPENTRACK_UDP_SIZE];
        for (i, v) in vals.iter().enumerate() {
            buf[i * 8..(i + 1) * 8].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            decode_opentrack_udp(&buf),
            Some([-1.5, -2.0, 3.25, 45.0, -10.0, 5.5])
        );

        let mut bad = buf;
        bad[0..8].copy_from_slice(&f64::NAN.to_le_bytes());
        assert!(decode_opentrack_udp(&bad).is_none());
        assert!(decode_opentrack_udp(&buf[..40]).is_none());
    }

    #[test]
    fn parses_simple_and_opentrack_key_tables() {
        let simple = "# comment\n1130, 0X12345678, 9abcdef0\n";
        let mut expected_simple = [0u8; 8];
        expected_simple[0..4].copy_from_slice(&0x1234_5678_u32.to_le_bytes());
        expected_simple[4..8].copy_from_slice(&0x9abc_def0_u32.to_le_bytes());
        assert_eq!(parse_cipher_key(simple, 1130), Some(expected_simple));
        assert!(parse_cipher_key(simple, 9999).is_none());

        // Game names in OpenTrack's CSV often contain commas.
        let csv = "1;DCS World, A-10C;FreeTrack20;V170;Yes;User;1130;0000112233445566778899\n";
        let mut expected_ot = [0u8; 8];
        expected_ot[0..4].copy_from_slice(&0x1122_3344_u32.to_le_bytes());
        expected_ot[4..8].copy_from_slice(&0x5566_7788_u32.to_le_bytes());
        assert_eq!(parse_cipher_key(csv, 1130), Some(expected_ot));

        // Multi-byte UTF-8 totaling 22 bytes must not panic on slice boundaries.
        let utf8_22_bytes = "1;Bad Key;FreeTrack20;V170;Yes;User;1130;ééééééééééé\n";
        assert_eq!(
            utf8_22_bytes.split(';').nth(7).map(str::trim).map(str::len),
            Some(22)
        );
        assert!(parse_cipher_key(utf8_22_bytes, 1130).is_none());

        // UTF-8 BOM on line 1 must not break parsing, and all-zero keys return None.
        let bom_simple = "\u{feff}1130, 0X12345678, 9abcdef0\n1131, 0x0, 0x0\n";
        assert_eq!(parse_cipher_key(bom_simple, 1130), Some(expected_simple));
        assert!(parse_cipher_key(bom_simple, 1131).is_none());

        // Latin-1 / Windows-1252 bytes in OpenTrack CSV titles are handled via lossy UTF-8.
        let latin1_csv = b"1;Caf\xe9 Racer;FreeTrack20;V170;Yes;User;1130;0000112233445566778899\n";
        assert_eq!(
            parse_cipher_key(&String::from_utf8_lossy(latin1_csv), 1130),
            Some(expected_ot)
        );

        let v160 = "1;Old Game;FreeTrack20;V160;Yes;User;1130;0000112233445566778899\n";
        assert!(parse_cipher_key(v160, 1130).is_none());

        let zero_ot = "1;Zero Key;FreeTrack20;V170;Yes;User;1130;0000000000000000000099\n";
        assert!(parse_cipher_key(zero_ot, 1130).is_none());
    }

    #[test]
    fn tir_scaling_clamps_and_handles_non_finite() {
        assert_eq!(deg_to_tir(f64::NAN), 0.0);
        assert_eq!(cm_to_tir(f64::INFINITY), 0.0);
        assert_eq!(deg_to_tir(360.0), TRACKIR_MAX_VAL);
        assert_eq!(cm_to_tir(-100.0), -TRACKIR_MAX_VAL);
    }

    #[test]
    fn tir5_cksum_and_enhanced_cipher_are_deterministic_and_invertible() {
        assert_eq!(tir5_cksum(&[]), 0);
        assert_eq!(tir5_cksum(&[1]), 0x9a76_b331);
        assert_eq!(tir5_cksum(&[1, 2]), 0xa24f_6154);
        assert_eq!(tir5_cksum(&[1, 2, 3]), 0x5052_ebfe);
        assert_eq!(tir5_cksum(&[1, 2, 3, 4]), 0xafef_7d13);
        assert_eq!(tir5_cksum(&[0u8; 68]), 0xbe74_85c2);

        let key = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let original = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09];
        let mut encrypted = original;
        apply_enhanced_cipher(&mut encrypted, &key);
        assert_ne!(encrypted, original);

        // Verify decryption reverses `apply_enhanced_cipher`.
        let mut decrypted = encrypted;
        let mut table_ptr: usize = 0;
        let mut var: u8 = 0x88;
        let mut size = decrypted.len();
        while size != 0 {
            size -= 1;
            let plain = decrypted[size] ^ key[table_ptr] ^ var;
            decrypted[size] = plain;
            var = var.wrapping_add((size as u8).wrapping_add(plain));
            table_ptr = (table_ptr + 1) % key.len();
        }
        assert_eq!(decrypted, original);
    }

    #[test]
    fn ffi_null_and_unaligned_pointers_work_safely() {
        // SAFETY: Passing null is explicitly handled by all four functions.
        unsafe {
            assert_eq!(NP_GetSignature(core::ptr::null_mut()), NP_ERR_INVALID_ARG);
            assert_eq!(NP_QueryVersion(core::ptr::null_mut()), NP_ERR_INVALID_ARG);
            assert_eq!(NP_GetData(core::ptr::null_mut()), NP_ERR_INVALID_ARG);
            assert_eq!(FTGetData(core::ptr::null_mut()), 0);
        }

        // Write into intentionally 1-byte-unaligned stack buffers (`offset 1`).
        let mut ver_buf = [0u8; core::mem::size_of::<u16>() + 1];
        let mut tir_buf = [0u8; core::mem::size_of::<TrackIrData>() + 1];
        let mut ft_buf = [0u8; core::mem::size_of::<FreeTrackData>() + 1];
        // SAFETY: Each buffer has at least `size_of::<T>()` writable bytes starting at offset 1.
        unsafe {
            assert_eq!(NP_QueryVersion(ver_buf[1..].as_mut_ptr().cast()), NP_OK);
            let ver = core::ptr::read_unaligned(ver_buf[1..].as_ptr().cast::<u16>());
            assert_eq!(ver, NP_VERSION_5_0);

            assert_eq!(NP_GetData(tir_buf[1..].as_mut_ptr().cast()), NP_OK);
            let tir = core::ptr::read_unaligned(tir_buf[1..].as_ptr().cast::<TrackIrData>());
            assert_eq!(tir.np_status, 1);

            assert_eq!(FTGetData(ft_buf[1..].as_mut_ptr().cast()), 1);
            let ft = core::ptr::read_unaligned(ft_buf[1..].as_ptr().cast::<FreeTrackData>());
            assert_eq!(ft.cam_width, 640);
            assert_eq!(ft.cam_height, 480);

            let mut sig = TrackIrSignature {
                dll_signature: [0xff; 200],
                app_signature: [0xff; 200],
            };
            assert_eq!(NP_GetSignature(&raw mut sig), NP_OK);
            assert!(sig.dll_signature.starts_with(b"precise head tracking"));
            assert!(sig.app_signature.starts_with(b"hardware camera"));
            assert_eq!(sig.dll_signature[199], 0);
            assert_eq!(sig.app_signature[199], 0);

            assert_eq!(
                core::ffi::CStr::from_ptr(FTGetDllVersion().cast()).to_bytes(),
                b"2.2.0.0"
            );
            assert_eq!(
                core::ffi::CStr::from_ptr(FTProvider().cast()).to_bytes(),
                b"OpenTrack"
            );
        }
    }

    #[test]
    fn pose_builders_apply_units_signs_checksum_and_cipher() -> Result<(), &'static str> {
        // UDP packet `[+10cm, +5cm, -2cm, +90deg, -45deg, +30deg]`
        let raw_udp = [10.0_f64, 5.0, -2.0, 90.0, -45.0, 30.0];
        let mut pkt = [0u8; OPENTRACK_UDP_SIZE];
        for (i, v) in raw_udp.iter().enumerate() {
            pkt[i * 8..(i + 1) * 8].copy_from_slice(&v.to_le_bytes());
        }
        let pose = decode_opentrack_udp(&pkt).ok_or("expected valid decoded UDP pose")?;

        // FreeTrack: (+X, +Y, +Z) in mm, (-Yaw, -Pitch, +Roll) in radians.
        let ft = build_freetrack_data(7, pose);
        assert_eq!(ft.data_id, 7);
        assert!((ft.x - 100.0).abs() < 1e-4);
        assert!((ft.y - 50.0).abs() < 1e-4);
        assert!((ft.z + 20.0).abs() < 1e-4);
        assert!((ft.yaw + std::f32::consts::FRAC_PI_2).abs() < 1e-4);
        assert!((ft.pitch - std::f32::consts::FRAC_PI_4).abs() < 1e-4);
        assert!((ft.roll - (30.0_f32).to_radians()).abs() < 1e-4);

        // TrackIR: unencrypted checksum matches `tir5_cksum` with `np_io_data = 0`,
        // and all 6 axis values match TrackIR scaling and sign conventions.
        let plain = build_trackir_bytes(true, 42, pose, None);
        // SAFETY: `plain` is 68 bytes representing an initialized `TrackIrData`.
        let tir = unsafe { core::ptr::read_unaligned(plain.as_ptr().cast::<TrackIrData>()) };
        assert_eq!(tir.np_status, 0);
        assert_eq!(tir.frame_signature, 42);
        assert!((tir.x - cm_to_tir(10.0)).abs() < 1e-3);
        assert!((tir.y - cm_to_tir(5.0)).abs() < 1e-3);
        assert!((tir.z - cm_to_tir(-2.0)).abs() < 1e-3);
        assert!((tir.yaw - deg_to_tir(-90.0)).abs() < 1e-3);
        assert!((tir.pitch - deg_to_tir(45.0)).abs() < 1e-3);
        assert!((tir.roll - deg_to_tir(30.0)).abs() < 1e-3);

        let stored_cksum = u32::from_le_bytes([plain[4], plain[5], plain[6], plain[7]]);
        let mut zeroed_cksum = plain;
        zeroed_cksum[4..8].fill(0);
        assert_eq!(stored_cksum, tir5_cksum(&zeroed_cksum));

        // TrackIR Enhanced Mode: encrypting produces distinct bytes that match applying the cipher.
        let key = [1, 2, 3, 4, 5, 6, 7, 8];
        let enc = build_trackir_bytes(true, 42, pose, Some(key));
        assert_ne!(enc, plain);
        let mut expected_enc = plain;
        apply_enhanced_cipher(&mut expected_enc, &key);
        assert_eq!(enc, expected_enc);
        Ok(())
    }

    #[test]
    fn drain_udp_receives_latest_valid_packet_and_ignores_invalid()
    -> Result<(), Box<dyn std::error::Error>> {
        let rx = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))?;
        rx.set_nonblocking(true)?;
        let rx_addr = rx.local_addr()?;

        let tx = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))?;
        let mut pkt = [0u8; OPENTRACK_UDP_SIZE];
        let vals = [2.0_f64, -3.0, 4.0, 15.0, -5.0, 1.0];
        for (i, v) in vals.iter().enumerate() {
            pkt[i * 8..(i + 1) * 8].copy_from_slice(&v.to_le_bytes());
        }
        tx.send_to(&pkt, rx_addr)?;
        // Follow with a truncated packet that must be ignored.
        tx.send_to(&[0u8; 12], rx_addr)?;

        let mut st = BridgeState::new();
        st.transmitting = true;
        st.socket = Some(rx);
        st.drain_udp();

        assert_eq!(st.frame_sig, 1);
        assert_eq!(st.data_id, 1);
        assert_eq!(st.last_pose, [-2.0, -3.0, 4.0, 15.0, -5.0, 1.0]);
        Ok(())
    }
}
