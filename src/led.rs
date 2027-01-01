//! WS2812 RGB LED Driver for MIDI Fighter 64 matching exact hardware timing.
//!
//! Layout & parallelism architecture:
//! - 64 Arcade Buttons total (128 physical WS2812 LEDs)
//! - 4 Strands of 32 physical LEDs each:
//!   - Strand 0: PB6 (PORTB bit 6, IO 0x05)  ┐
//!   - Strand 2: PB5 (PORTB bit 5, IO 0x05)  ├─ sent in PARALLEL via `out PORTB`
//!   - Strand 3: PB4 (PORTB bit 4, IO 0x05)  ┘
//!   - Strand 1: PC6 (PORTC bit 6, IO 0x08)  ──── sent sequentially

use crate::delay::delay_us;
use core::arch::asm;

pub const NUM_BUTTONS: usize = 64;
pub const LEDS_PER_BUTTON: usize = 2;
pub const BUTTONS_PER_STRAND: usize = 16;
pub const LEDS_PER_STRAND: usize = BUTTONS_PER_STRAND * LEDS_PER_BUTTON; // 32 LEDs per strand
pub const NUM_STRANDS: usize = 4;
pub const TOTAL_LEDS: usize = LEDS_PER_STRAND * NUM_STRANDS; // 128 LEDs total

/// Max color units (R+G+B) across all 128 LEDs to stay within the USB 500mA budget
/// (matches DJTT's 2026 OFW budget of 4608 × 2 LEDs per button = 9216).
pub const SAFE_MAX_COLOR_SUM: u32 = 9216;

/// Furthest dirty LED count (`0..=32`) per output port for lazy WS2812 redraws.
///
/// Because WS2812 strands are daisy-chained shift registers, updating up to LED `k`
/// only requires shifting `k + 1` LEDs followed by the latch pulse; LEDs `k + 1..32`
/// retain their previously latched colors untouched.
///
/// - `portb_len`: Strands 0 (PB6), 2 (PB5), and 3 (PB4) — driven in parallel.
/// - `portc_len`: Strand 1 (PC6) — driven sequentially.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DirtyPorts {
    portb_len: u8,
    portc_len: u8,
}

impl DirtyPorts {
    pub const NONE: Self = Self {
        portb_len: 0,
        portc_len: 0,
    };
    pub const ALL: Self = Self {
        portb_len: LEDS_PER_STRAND as u8,
        portc_len: LEDS_PER_STRAND as u8,
    };

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.portb_len == 0 && self.portc_len == 0
    }

    #[inline(always)]
    pub const fn mark(&mut self, other: Self) {
        if other.portb_len > self.portb_len {
            self.portb_len = other.portb_len;
        }
        if other.portc_len > self.portc_len {
            self.portc_len = other.portc_len;
        }
    }

    /// Mark a single physical LED (`0..128`) as dirty, extending its port's transmit length.
    #[inline(always)]
    pub const fn mark_led(&mut self, led_idx: usize) {
        let len = ((led_idx & (LEDS_PER_STRAND - 1)) + 1) as u8;
        if (led_idx >> 5) == 1 {
            if len > self.portc_len {
                self.portc_len = len;
            }
        } else if len > self.portb_len {
            self.portb_len = len;
        }
    }

    /// Mark both LEDs of physical button `btn` (`0..64`) as dirty.
    #[inline(always)]
    pub const fn mark_button(&mut self, btn: usize) {
        // Second LED of the button is always the furthest of the pair on the strand.
        self.mark_led(btn * LEDS_PER_BUTTON + 1);
    }
}

/// Represents an RGB color value (0–255 per channel).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Color {
    /// Used to clear the LED buffer to black (all off) before each frame.
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0 };

    /// Used for the bootloader indicator checkerboard pattern.
    ///
    /// Orange is chosen to tell the user they got here from OUR firmware,
    /// and not official one (since that one uses blue).
    pub const ORANGE: Self = Self {
        r: 255,
        g: 80,
        b: 0,
    };

    /// Used for panic handler red checkerboard indicator.
    pub const RED: Self = Self { r: 255, g: 0, b: 0 };

    /// Used for USB Keyboard mode indicator.
    #[cfg(feature = "keyboard")]
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
    };

    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Construct a Color from 6-bit (0–63) RGB components using fast bit-replication scaling (maps 0..=63 to 0..=255 without division).
    #[inline(always)]
    pub const fn from_rgb6(r: u8, g: u8, b: u8) -> Self {
        let r8 = (r << 2) | (r >> 4);
        let g8 = (g << 2) | (g >> 4);
        let b8 = (b << 2) | (b >> 4);
        Self::new(r8, g8, b8)
    }

    /// Dynamically scale brightness by a fraction (scale / 256).
    /// If an original color channel was > 0, we ensure it never rounds down to 0,
    /// so that very dim colors aren't entirely extinguished by scaling.
    #[inline(always)]
    pub const fn scale_brightness(self, scale: u16) -> Self {
        if scale >= 256 {
            return self;
        }
        let sr = (self.r as u16 * scale) >> 8;
        let sg = (self.g as u16 * scale) >> 8;
        let sb = (self.b as u16 * scale) >> 8;

        Self {
            r: if self.r > 0 && sr == 0 { 1 } else { sr as u8 },
            g: if self.g > 0 && sg == 0 { 1 } else { sg as u8 },
            b: if self.b > 0 && sb == 0 { 1 } else { sb as u8 },
        }
    }
}

/// Set both WS2812 LEDs for a physical button (0..63) to `color`.
#[inline(always)]
pub const fn set_button_color(host_leds: &mut [Color; TOTAL_LEDS], btn: usize, color: Color) {
    if btn < NUM_BUTTONS {
        host_leds[btn * 2] = color;
        host_leds[btn * 2 + 1] = color;
    }
}

pub const fn compute_power_scale(total_sum: u32) -> u16 {
    if total_sum > SAFE_MAX_COLOR_SUM {
        // (9216 * 256) / total_sum == 36864 / (total_sum >> 6), keeping 16-bit division.
        36864u16 / (total_sum >> 6) as u16
    } else {
        256
    }
}

/// Calculate dynamic power scale factor (0-256) across all LEDs.
/// Returns 256 (unscaled) whenever total draw stays within `SAFE_MAX_COLOR_SUM`,
/// so lazy per-port redraws are never interrupted unless overcurrent protection engages.
#[cfg(feature = "dynamic-lighting")]
#[optimize(speed)]
pub fn compute_safe_scale(host_leds: &[Color; TOTAL_LEDS]) -> u16 {
    let mut total_sum: u32 = 0;
    for c in host_leds.iter() {
        total_sum += c.r as u32 + c.g as u32 + c.b as u32;
    }

    compute_power_scale(total_sum)
}

// ── Parallel bit buffer ───────────────────────────────────────────────────────

/// Pre-computed PORTB output masks for parallel WS2812 transmission.
///
/// Contains 768 bytes representing 32 LED positions × 3 WS2812 bytes (G, R, B)
/// × 8 bits, MSB first. Each byte encodes the PORTB mid-phase value for one
/// simultaneous bit across strands 0 (PB6), 2 (PB5), and 3 (PB4):
///
/// ```text
/// masks[n] = (strand0_bit_n << 6) | (strand2_bit_n << 5) | (strand3_bit_n << 4)
/// ```
///
/// This cannot be a compile-time constant because LED colours are driven by
/// live MIDI messages from the host and change every frame. The struct IS
/// `const`-constructible (all zeros), so it can live in BSS as a `static mut`.
///
/// Use [`fill_parallel_buffer_into`] to populate it before each transmission.
pub struct ParallelBitBuffer {
    pub masks: [u8; 768],
}

impl ParallelBitBuffer {
    /// Construct a zeroed buffer. Suitable for `static mut` initialisation.
    pub const fn new() -> Self {
        Self { masks: [0u8; 768] }
    }
}

/// Pre-compute the 768 PORTB mid-phase masks from the full LED colour array.
///
/// Runs in unconstrained Rust — no timing requirements. Call once per frame,
/// before [`LedDriver::send_portb_parallel`].
///
/// Strand → `host_leds` slice mapping:
/// - Strand 0 (PB6, bit 6): `host_leds[  0 ..  32]`
/// - Strand 1 (PC6):        `host_leds[ 32 ..  64]`  ← handled separately
/// - Strand 2 (PB5, bit 5): `host_leds[ 64 ..  96]`
/// - Strand 3 (PB4, bit 4): `host_leds[ 96 .. 128]`
///
/// Pack 8 simultaneous bits from 3 color channel bytes into 8 consecutive PORTB mask bytes.
///
/// Strand 0 maps to PB6 (0x40), Strand 2 to PB5 (0x20), Strand 3 to PB4 (0x10).
/// Tests each bit directly (MSB first) to eliminate multi-bit shifts on AVR.
#[inline(always)]
fn pack_channel_into(b0: u8, b2: u8, b3: u8, dest: &mut [u8]) {
    if (b0 | b2 | b3) == 0 {
        dest[..8].fill(0);
        return;
    }

    macro_rules! pack_bit {
        ($mask:literal, $idx:literal) => {
            let mut m = 0u8;
            if (b0 & $mask) != 0 {
                m |= 0x40; // PB6
            }
            if (b2 & $mask) != 0 {
                m |= 0x20; // PB5
            }
            if (b3 & $mask) != 0 {
                m |= 0x10; // PB4
            }
            dest[$idx] = m;
        };
    }

    pack_bit!(0x80, 0);
    pack_bit!(0x40, 1);
    pack_bit!(0x20, 2);
    pack_bit!(0x10, 3);
    pack_bit!(0x08, 4);
    pack_bit!(0x04, 5);
    pack_bit!(0x02, 6);
    pack_bit!(0x01, 7);
}

#[optimize(speed)]
pub fn fill_parallel_buffer_into(
    buf: &mut ParallelBitBuffer,
    host_leds: &[Color; TOTAL_LEDS],
    led_count: usize,
    #[cfg(feature = "dynamic-lighting")] scale: u16,
) {
    let mut idx = 0usize;
    let count = if led_count > LEDS_PER_STRAND {
        LEDS_PER_STRAND
    } else {
        led_count
    };

    for led_pos in 0..count {
        #[cfg(feature = "dynamic-lighting")]
        let (c0, c2, c3) = if scale >= 256 {
            (
                host_leds[led_pos],
                host_leds[LEDS_PER_STRAND * 2 + led_pos],
                host_leds[LEDS_PER_STRAND * 3 + led_pos],
            )
        } else {
            (
                host_leds[led_pos].scale_brightness(scale),
                host_leds[LEDS_PER_STRAND * 2 + led_pos].scale_brightness(scale),
                host_leds[LEDS_PER_STRAND * 3 + led_pos].scale_brightness(scale),
            )
        };
        #[cfg(not(feature = "dynamic-lighting"))]
        let (c0, c2, c3) = (
            host_leds[led_pos],
            host_leds[LEDS_PER_STRAND * 2 + led_pos],
            host_leds[LEDS_PER_STRAND * 3 + led_pos],
        );

        // Fast path: if all three strands at this position are completely black,
        // fill all 24 bitmasks with zero and skip bit packing.
        if (c0.g | c0.r | c0.b | c2.g | c2.r | c2.b | c3.g | c3.r | c3.b) == 0 {
            buf.masks[idx..idx + 24].fill(0);
            idx += 24;
            continue;
        }

        // WS2812 wire order: G → R → B.
        pack_channel_into(c0.g, c2.g, c3.g, &mut buf.masks[idx..idx + 8]);
        idx += 8;
        pack_channel_into(c0.r, c2.r, c3.r, &mut buf.masks[idx..idx + 8]);
        idx += 8;
        pack_channel_into(c0.b, c2.b, c3.b, &mut buf.masks[idx..idx + 8]);
        idx += 8;
    }
}

// ── I/O port addresses on ATmega32U4 ─────────────────────────────────────────
const PORTC_IO: u8 = 0x08;

// ── WS2812 bit-bang: unrolled SBRS technique (PC6 / strand 1 only) ───────────

/// Generic WS2812 bit-bang byte transmission for a single I/O PORT and PIN.
/// Direct sbi/cbi instructions guarantee exact cycle-accurate WS2812 timing.
///
/// These cannot be ported to `delay` functions because we need sub-microsecond precision.
///
/// # Implementation — unrolled, branch-free SBRS technique
///
/// The original implementation used a `while mask != 0` loop with an `if/else`
/// branch to select between the two asm paths. That added ~5 overhead cycles per
/// bit (mask shift + loop-back branch + loop-test), totalling ~3 072 wasted cycles
/// across a full 128-LED frame (~192 µs at 16 MHz).
///
/// This version uses the AVR `sbrs` (Skip if Bit in Register Set) instruction
/// to implement a branch-free select, and unrolls all 8 bits with a macro so
/// there is no loop counter, no shift, and no jump.
///
/// ## Timing per bit at 16 MHz (1 cycle = 62.5 ns):
///
/// ```text
/// sbi  PORT, PIN       ; 2 cy → pin goes HIGH
/// nop × 2              ; 2 cy: T0H padding
/// sbrs byte, N         ; 2 cy (skip, bit=1) | 1 cy (fall-through, bit=0)
/// cbi  PORT, PIN       ; [bit=0: 2 cy → pin goes LOW early] | [bit=1: SKIPPED]
/// nop × 4              ; 4 cy: T1H padding
/// cbi  PORT, PIN       ; [bit=1: 2 cy → pin goes LOW] | [bit=0: 2 cy, harmless re-assert]
/// nop × 7              ; 7 cy: LOW hold
/// ```
///
/// | Signal | Cycles | Time    | Spec Range     |
/// |--------|--------|---------|----------------|
/// | T1H    | 11 cy  | 687 ns  | 650 – 800 ns   |
/// | T0H    | 5 cy   | 312 ns  | 250 – 400 ns   |
#[inline(always)]
unsafe fn send_byte_pin<const PORT: u8, const PIN: u8>(byte: u8) {
    // Emit one bit using the SBRS skip trick.
    //
    // `sbrs b, N` skips the immediately following instruction when bit N of
    // register `b` is set. For bit=1 it skips the early `cbi`, letting the
    // pin stay HIGH through 4 NOPs before the unconditional `cbi` pulls it
    // LOW (T1H ≈ 11 cycles = 687.5 ns). For bit=0 it falls through to the
    // early `cbi` (T0H ≈ 5 cycles = 312.5 ns).
    macro_rules! send_bit {
        ($bit:literal) => {
            unsafe {
                asm!(
                    "sbi {port}, {pin}",          // pin HIGH
                    "nop", "nop",                 // T0H pad
                    "sbrs {b}, {bit}",            // skip early cbi if bit=1
                    "cbi {port}, {pin}",          // [bit=0] pin LOW  (T0H ≈ 5 cy = 312.5 ns)
                    "nop", "nop", "nop", "nop",   // T1H pad
                    "cbi {port}, {pin}",          // [bit=1] pin LOW  (T1H ≈ 11 cy = 687.5 ns)
                    "nop", "nop", "nop", "nop",
                    "nop", "nop", "nop",          // LOW hold (7 cy)
                    port = const PORT,
                    pin  = const PIN,
                    b    = in(reg) byte,
                    bit  = const $bit,
                    options(nomem, nostack),
                );
            }
        };
    }

    // MSB-first, fully unrolled — no loop, no mask register, no branch.
    send_bit!(7);
    send_bit!(6);
    send_bit!(5);
    send_bit!(4);
    send_bit!(3);
    send_bit!(2);
    send_bit!(1);
    send_bit!(0);
}

#[inline(never)]
pub unsafe fn send_byte_pc6(byte: u8) {
    unsafe { send_byte_pin::<PORTC_IO, 6>(byte) };
}

// ── LED Transmission Functions ───────────────────────────────────────────────

/// Last applied dynamic power scale factor, so `render_frame` promotes to a full
/// redraw only when global power scaling actually changes.
#[cfg(feature = "dynamic-lighting")]
static mut LAST_SCALE: u16 = 256;

/// Transmit strands 0 (PB6), 2 (PB5), and 3 (PB4) simultaneously in ~0.91 ms (or less for partial frames).
///
/// Reads from a pre-computed [`ParallelBitBuffer`] produced by
/// [`fill_parallel_buffer_into`]. Three PORTB data lines are driven by a single
/// `out PORTB, mask` per phase — one pass replaces three sequential strand calls.
///
/// ## Per-bit timing at 16 MHz (1 cycle = 62.5 ns)
///
/// ```text
///  out PORTB, 0x70   ; 1 cy:  PB6 | PB5 | PB4 = HIGH
///  nop               ; 1 cy:  │
///  ld mid, Z+        ; 2 cy:  ├── T0H window: 4 cy = 250 ns ──┐
///  out PORTB, mid    ; 1 cy:  0-bit pins go LOW               │
///  nop × 4           ; 4 cy:  │                               │
///  out PORTB, 0x00   ; 1 cy:  all pins go LOW    T1H: 9 cy = 562 ns
///  nop × 5           ; 5 cy:  │
///  sbiw cnt, 1       ; 2 cy:  ├── LOW hold ───────────────────┘
///  brne loop         ; 2 cy:  │  (T0L ≈ 14 cy = 875 ns, T1L ≈ 9 cy = 562 ns)
/// ```
///
/// The `ld Z+` load is placed inside the T0H window so it serves as both
/// a data fetch and a timing delay — zero wasted cycles.
pub fn send_portb_parallel(buf: &ParallelBitBuffer, bit_count: u16) {
    if bit_count == 0 {
        return;
    }
    // Safety: buf.masks is a valid, initialised 768-byte array and bit_count <= 768.
    // Z (r31:r30) is used as the auto-incrementing data pointer.
    // sbiw operates on the reg_iw pair chosen by the compiler for `cnt`.
    // options(nostack): we touch SRAM via `ld Z+` but not the stack.
    let z_addr = buf.masks.as_ptr() as usize;
    unsafe {
        asm!(
            "99:",
            "out 0x05, {high}",          // 1 cy: ALL HIGH  (PB6 | PB5 | PB4)
            "nop",                        // 1 cy: T0H pad
            "ld {mid}, Z+",              // 2 cy: load mid-mask, advance Z  ← T0H pad
            "out 0x05, {mid}",           // 1 cy: 0-bit pins LOW  → T0H = 4 cy = 250 ns
            "nop",                        // 1 cy: T1H pad
            "nop",                        // 1 cy
            "nop",                        // 1 cy
            "nop",                        // 1 cy
            "out 0x05, {zero}",          // 1 cy: ALL LOW         → T1H = 9 cy = 562 ns
            "nop",                        // 1 cy: LOW hold
            "nop",                        // 1 cy
            "nop",                        // 1 cy
            "nop",                        // 1 cy
            "nop",                        // 1 cy
            "sbiw {cnt}, 1",             // 2 cy: decrement 16-bit loop counter
            "brne 99b",                  // 2 cy (taken) / 1 cy (not taken)
            high = in(reg) 0x70u8,       // PB6 | PB5 | PB4 HIGH mask (constant)
            zero = in(reg) 0x00u8,       // ALL-LOW mask (constant)
            mid  = out(reg) _,           // scratch register for loaded mask
            cnt  = inout(reg_iw) bit_count => _, // 16-bit loop counter (sbiw-compatible pair)
            inout("Z") z_addr => _,      // Z = data pointer; modified by ld Z+
            options(nostack),
        );
    }
}

/// Transmit strand 1 (LEDs 32..63) on PC6. ~0.96 ms. Call `poll()` after.
///
/// Accepts up to [`LEDS_PER_STRAND`] (32) colours.
/// Pass `&host_leds[LEDS_PER_STRAND..LEDS_PER_STRAND + count]`.
#[optimize(speed)]
pub fn send_strand1(leds: &[Color], #[cfg(feature = "dynamic-lighting")] scale: u16) {
    unsafe {
        for color in leds {
            #[cfg(feature = "dynamic-lighting")]
            let color = color.scale_brightness(scale);
            #[cfg(not(feature = "dynamic-lighting"))]
            let color = *color;

            send_byte_pc6(color.g);
            send_byte_pc6(color.r);
            send_byte_pc6(color.b);
        }
    }
}

/// Latch the frame by holding all lines LOW for >50 µs.
/// Call once after all strands are sent.
pub fn latch_frame() {
    delay_us(80);
}

/// Complete frame render pipeline: computes safe scaling (if enabled), fills parallel bit buffer,
/// polls USB, transmits only dirty ports (up to furthest dirty LED), polls USB, and latches.
pub fn render_frame(
    par_buf: &mut ParallelBitBuffer,
    host_leds: &[Color; TOTAL_LEDS],
    dirty: DirtyPorts,
) {
    if dirty.is_empty() {
        return;
    }

    #[cfg(feature = "dynamic-lighting")]
    let (final_scale, dirty) = {
        let scale = compute_safe_scale(host_leds);
        // SAFETY: single-threaded AVR firmware.
        let prev = unsafe { core::ptr::read(&raw const LAST_SCALE) };
        if scale != prev {
            unsafe { core::ptr::write(&raw mut LAST_SCALE, scale) };
            (scale, DirtyPorts::ALL)
        } else {
            (scale, dirty)
        }
    };

    if dirty.portb_len > 0 {
        let count = dirty.portb_len as usize;
        #[cfg(feature = "dynamic-lighting")]
        fill_parallel_buffer_into(par_buf, host_leds, count, final_scale);
        #[cfg(not(feature = "dynamic-lighting"))]
        fill_parallel_buffer_into(par_buf, host_leds, count);

        crate::usb::poll();

        send_portb_parallel(par_buf, (count as u16) * 24);
        crate::usb::poll();
    }

    if dirty.portc_len > 0 {
        let count = dirty.portc_len as usize;
        #[cfg(feature = "dynamic-lighting")]
        send_strand1(
            &host_leds[LEDS_PER_STRAND..LEDS_PER_STRAND + count],
            final_scale,
        );
        #[cfg(not(feature = "dynamic-lighting"))]
        send_strand1(&host_leds[LEDS_PER_STRAND..LEDS_PER_STRAND + count]);

        crate::usb::poll();
    }

    latch_frame();
}

/// Send a fixed checkerboard pattern of `color` (on even buttons) and BLACK (on odd buttons).
///
/// This is used for internal states of the firmware:
/// - Bootloader entry: ORANGE checkerboard
/// - Panic handler: RED checkerboard
pub fn send_checkerboard_direct(par_buf: &mut ParallelBitBuffer, color: Color) {
    // Pre-compute scaled colour bytes (GRB wire order for WS2812).
    // For a 32-LED checkerboard at 16 ON buttons × 2 LEDs × R=255:
    // total = 16 * 2 * 255 = 8160 units. Apply the same power cap as normal.
    //
    // Simple fixed scale: 32 ON buttons × 2 LEDs × (r+g+b) vs SAFE_MAX_COLOR_SUM.
    let num_on_leds: u32 = 64; // 32 buttons ON × 2 LEDs each across 64 buttons total
    let per_led_sum = color.r as u32 + color.g as u32 + color.b as u32;
    let total_sum = per_led_sum * num_on_leds;
    let scale: u16 = compute_power_scale(total_sum);
    let c = color.scale_brightness(scale);

    // Fill par_buf for strands 0, 2, 3 simultaneously (PORTB parallel).
    let mut idx = 0usize;
    for led_pos in 0..LEDS_PER_STRAND {
        let btn_in_strand = led_pos / 2; // 0..15
        let is_on = ((btn_in_strand >> 3) + (btn_in_strand & 7)) & 1 == 0;

        let (g, r, b) = if is_on {
            (c.g, c.r, c.b)
        } else {
            (0u8, 0u8, 0u8)
        };

        #[allow(
            clippy::tuple_array_conversions,
            reason = "unfolding leads to uglier code"
        )]
        for val in [g, r, b] {
            for bit in (0..8u8).rev() {
                par_buf.masks[idx] = if (val & (1 << bit)) != 0 { 0x70 } else { 0x00 };
                idx += 1;
            }
        }
    }
    send_portb_parallel(par_buf, (LEDS_PER_STRAND as u16) * 24);

    // Send strand 1 (PC6) sequentially
    unsafe {
        for led_pos in 0..LEDS_PER_STRAND {
            let btn_in_strand = led_pos / 2;
            let is_on = ((btn_in_strand >> 3) + (btn_in_strand & 7)) & 1 == 0;
            let (g, r, b) = if is_on { (c.g, c.r, c.b) } else { (0, 0, 0) };
            send_byte_pc6(g);
            send_byte_pc6(r);
            send_byte_pc6(b);
        }
    }

    // Display the frame
    latch_frame();
}

/// Display a panic indicator on the 8×8 grid without calling `usb::poll()`:
/// - Rows 0..7 (bottom 7 rows): red checkerboard
/// - Row 7 (top row): 8-bit `stage` code in binary (col 0 = MSB bit 7 .. col 7 = LSB bit 0),
///   green = 1, off = 0.
pub fn send_panic_pattern(
    par_buf: &mut ParallelBitBuffer,
    host_leds: &mut [Color; TOTAL_LEDS],
    stage: u8,
) {
    let green = Color::new(0, 255, 0);

    for row in 0..8u8 {
        for col in 0..8u8 {
            let btn = crate::buttons::cell_to_btn(row, col);
            let color = if row == 7 {
                let bit = 7 - col;
                if (stage & (1u8 << bit)) != 0 {
                    green
                } else {
                    Color::BLACK
                }
            } else if ((row + col) & 1) == 0 {
                Color::RED
            } else {
                Color::BLACK
            };
            set_button_color(host_leds, btn, color);
        }
    }

    #[cfg(feature = "dynamic-lighting")]
    let scale = compute_safe_scale(host_leds);

    #[cfg(feature = "dynamic-lighting")]
    fill_parallel_buffer_into(par_buf, host_leds, LEDS_PER_STRAND, scale);
    #[cfg(not(feature = "dynamic-lighting"))]
    fill_parallel_buffer_into(par_buf, host_leds, LEDS_PER_STRAND);

    send_portb_parallel(par_buf, (LEDS_PER_STRAND as u16) * 24);

    #[cfg(feature = "dynamic-lighting")]
    send_strand1(&host_leds[LEDS_PER_STRAND..LEDS_PER_STRAND * 2], scale);
    #[cfg(not(feature = "dynamic-lighting"))]
    send_strand1(&host_leds[LEDS_PER_STRAND..LEDS_PER_STRAND * 2]);

    latch_frame();
}
