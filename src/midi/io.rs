//! MIDI message sending for MIDI Fighter 64.
//!
//! Note mapping matches the original C firmware (midi.c / constants.h):
//!   `MIDI_BASENOTE` = 36 (C2), button N → note 36 + N
//!   `MIDI_CHANNEL`  = 14 (0-indexed on the wire, shown as Ch.15 in DAWs)
//!   `MIDI_VELOCITY` = 74
//!
//! Debounce strategy (low-latency):
//!   - `NoteOn` fires immediately on the FIRST press edge (falling).
//!   - `NoteOff` fires immediately on the FIRST release edge (rising).
//!   - Subsequent transitions within the debounce window are ignored.

use crate::led::DirtyPorts;
use usbd_midi::data::{
    byte::{from_traits::FromClamped, u7::U7},
    midi::{channel::Channel, message::Message, notes::Note},
    usb_midi::{cable_number::CableNumber, usb_midi_event_packet::UsbMidiEventPacket},
};

// ── Constants matching C firmware defaults ────────────────────────────────────

/// MIDI note for button 0 (C2 = 36). Button N → `MIDI_BASENOTE` + N.
pub const MIDI_BASENOTE: u8 = 36;

/// MIDI channel (0-indexed wire value). 14 = Channel 15 in DAW display.
const MIDI_CHANNEL: Channel = Channel::Channel15;

/// Default note-on velocity.
///
/// NOTE: The 2017 MF64 C firmware used 74, but Launchpads always send 127, so we do the same for consistency.
const MIDI_VELOCITY: u8 = 127;

/// Quiet samples used to finish a MIDI update burst (~210 µs total).
const IDLE_CYCLES_STABLE: u8 = 20;
const NOTE_OFF_DELAY_MS: u8 = 2;
const NOTE_OFF_BITMAP_BYTES: usize = crate::led::TOTAL_LEDS / 8;

// ── Note number → usbd-midi Note ─────────────────────────────────────────────

/// Convert a raw MIDI note number (0-127) to the `usbd-midi` Note enum.
/// `Note` is `#[repr(u8)]` starting at C1m = 0, so we can transmute safely
/// as long as the value is ≤ 127 (which our range 36-99 always is).
#[inline(always)]
fn note_from_u8(n: u8) -> Note {
    // Safety: Note is repr(u8) with variants 0-127; n is always ≤ 99 here.
    unsafe { core::mem::transmute::<u8, Note>(n) }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Send MIDI NoteOn/NoteOff for button state transitions.
pub fn send_button_events(pressed_mask: crate::buttons::ButtonMask, released_mask: crate::buttons::ButtonMask) {
    crate::buttons::for_each_button(pressed_mask, |btn| send_button_event(btn, true));
    crate::buttons::for_each_button(released_mask, |btn| send_button_event(btn, false));
}

/// Send a single NoteOn or NoteOff event for a button with retry logic on USB buffer full.
pub fn send_button_event(btn: u8, pressed: bool) {
    let note_num = MIDI_BASENOTE + btn;

    // Retry a few times if the TX endpoint is busy (e.g. simultaneous
    // button releases filling the FIFO). Silently dropping NoteOffs
    // causes LEDs to stay lit in the host DAW.
    for _ in 0..core::hint::black_box(4u8) {
        let packet = UsbMidiEventPacket {
            cable_number: CableNumber::Cable0,
            message: if pressed {
                Message::NoteOn(
                    MIDI_CHANNEL,
                    note_from_u8(note_num),
                    U7::from_clamped(MIDI_VELOCITY),
                )
            } else {
                Message::NoteOff(
                    MIDI_CHANNEL,
                    note_from_u8(note_num),
                    U7::from_clamped(MIDI_VELOCITY),
                )
            },
        };
        if crate::usb::midi::send_raw_packet(packet.into()).is_ok() {
            break;
        }
        crate::usb::poll(); // flush the TX endpoint and retry
    }
}

// ── MIDI Packet Receiver ──────────────────────────────────────────────────────

/// Handles incoming USB MIDI packets and maps host note/velocity commands to LED colors.
pub struct MidiRx {
    note_off_stage0: [u8; NOTE_OFF_BITMAP_BYTES],
    note_off_stage1: [u8; NOTE_OFF_BITMAP_BYTES],
    note_off_clock_ms: u8,
    note_off_clock_started: bool,
}

pub struct MidiBatch {
    pub dirty: DirtyPorts,
    pub activity: bool,
    #[cfg(feature = "instrumentation")]
    pub packets: u16,
}

impl MidiRx {
    pub const fn new() -> Self {
        Self {
            note_off_stage0: [0; NOTE_OFF_BITMAP_BYTES],
            note_off_stage1: [0; NOTE_OFF_BITMAP_BYTES],
            note_off_clock_ms: 0,
            note_off_clock_started: false,
        }
    }

    #[inline(always)]
    const fn cancel_note_off(&mut self, led_index: usize) {
        let byte = led_index >> 3;
        let mask = !(1 << (led_index & 7));
        self.note_off_stage0[byte] &= mask;
        self.note_off_stage1[byte] &= mask;
    }

    #[inline(always)]
    const fn schedule_note_off(&mut self, led_index: usize) {
        let byte = led_index >> 3;
        let mask = 1 << (led_index & 7);
        self.note_off_stage1[byte] &= !mask;
        self.note_off_stage0[byte] |= mask;
    }

    /// Advance the pending-off bitsets by whole millisecond buckets.
    /// Two stages preserve the OFW behavior with 32 bytes instead of one
    /// timestamp byte per LED; the Timer1 clock is sampled at 1.024 ms steps.
    fn advance_note_offs(
        &mut self,
        host_leds: &mut [crate::led::Color; crate::led::TOTAL_LEDS],
        timer_tick: u16,
    ) -> DirtyPorts {
        let now_ms = ((timer_tick >> 4) as u8) & 0x7F;
        if !self.note_off_clock_started {
            self.note_off_clock_ms = now_ms;
            self.note_off_clock_started = true;
            return DirtyPorts::NONE;
        }

        let elapsed = now_ms.wrapping_sub(self.note_off_clock_ms) & 0x7F;
        if elapsed == 0 {
            return DirtyPorts::NONE;
        }
        self.note_off_clock_ms = now_ms;

        let mut dirty = DirtyPorts::NONE;
        for byte in 0..NOTE_OFF_BITMAP_BYTES {
            let expired = if elapsed >= NOTE_OFF_DELAY_MS {
                let mask = self.note_off_stage0[byte] | self.note_off_stage1[byte];
                self.note_off_stage0[byte] = 0;
                self.note_off_stage1[byte] = 0;
                mask
            } else {
                let mask = self.note_off_stage1[byte];
                self.note_off_stage1[byte] = self.note_off_stage0[byte];
                self.note_off_stage0[byte] = 0;
                mask
            };

            let mut pending = expired;
            while pending != 0 {
                let led_index = byte * 8 + pending.trailing_zeros() as usize;
                if host_leds[led_index] != crate::led::Color::BLACK {
                    host_leds[led_index] = crate::led::Color::BLACK;
                    dirty.mark_led(led_index);
                }
                pending &= pending - 1;
            }
        }
        dirty
    }

    /// Collect the current MIDI burst through a short idle window.
    /// LED transmission itself remains scheduled by the fixed-rate renderer.
    ///
    /// Updates `host_leds`, cancels `animating` if host data arrives, and returns
    /// Per-batch state and the number of USB-MIDI packets drained.
    #[optimize(speed)]
    pub fn drain_stable_batch(
        &mut self,
        host_leds: &mut [crate::led::Color; crate::led::TOTAL_LEDS],
        animating: &mut bool,
        #[cfg(feature = "apollo")] mut sysex_parser_opt: Option<
            &mut crate::midi::sysex::SysExParser,
        >,
        #[cfg(not(feature = "apollo"))] _sysex_parser_opt: Option<&mut ()>,
        mut read_timer_tick: impl FnMut() -> u16,
    ) -> MidiBatch {
        let mut dirty = DirtyPorts::NONE;
        let mut activity = false;
        #[cfg(feature = "instrumentation")]
        let mut packets = 0u16;
        let mut idle_cycles = 0u8;
        let mut has_received_data = false;

        loop {
            crate::usb::poll();
            let mut read_any = false;
            while let Some(packet) = crate::usb::midi::read_packet() {
                #[cfg(feature = "instrumentation")]
                {
                    packets = packets.saturating_add(1);
                }
                read_any = true;
                has_received_data = true;
                let status = packet[1];
                let note = packet[2];
                let velocity = packet[3];
                let channel = status & 0x0F;
                let cmd = status & 0xF0;
                let cin = packet[0] & 0x0F;

                // SysEx processing
                if (0x4..=0x7).contains(&cin) {
                    #[cfg(feature = "apollo")]
                    {
                        if let Some(sysex_parser) = sysex_parser_opt.as_deref_mut() {
                            let sysex_dirty = sysex_parser.process_packet(&packet, host_leds);
                            if !sysex_dirty.is_empty() {
                                activity = true;
                                dirty.mark(sysex_dirty);
                                if *animating {
                                    *animating = false; // Stop animation if host sends data
                                    host_leds.fill(crate::led::Color::BLACK);
                                    self.note_off_stage0.fill(0);
                                    self.note_off_stage1.fill(0);
                                    dirty = DirtyPorts::ALL;
                                }
                            }
                        }
                    }
                    continue; // Skip the standard Note/CC processing for SysEx
                }

                let is_on = (cmd == 0x90) && (velocity > 0);
                let is_off = (cmd == 0x80) || ((cmd == 0x90) && (velocity == 0));
                let is_cc = cmd == 0xB0;

                if is_on || is_off || is_cc {
                    activity = true;
                    if *animating {
                        *animating = false; // Stop animation if host sends data
                        host_leds.fill(crate::led::Color::BLACK);
                        self.note_off_stage0.fill(0);
                        self.note_off_stage1.fill(0);
                        dirty = DirtyPorts::ALL;
                    }
                }

                // Handle MIDI Panic / All Notes Off (CC 123) sent when playback stops.
                if is_cc && note == 123 {
                    self.note_off_stage0.fill(0);
                    self.note_off_stage1.fill(0);
                    for (led_idx, led) in host_leds.iter_mut().enumerate() {
                        if *led != crate::led::Color::BLACK {
                            *led = crate::led::Color::BLACK;
                            dirty.mark_led(led_idx);
                        }
                    }
                } else if (is_on || is_off) && (MIDI_BASENOTE..(MIDI_BASENOTE + 64)).contains(&note)
                {
                    // Process LED updates on supported MIDI Fighter channels:
                    // - Ch 3, 4, 5 (wire 2, 3, 4): standard MF64 / Ableton (both / LED 0 / LED 1)
                    // - Ch 6, 7, 8 (wire 5, 6, 7): MIDI Manager default MF64 mapping (both / LED 0 / LED 1)
                    let is_supported_channel = matches!(channel, 2..=7);
                    if is_supported_channel {
                        let btn = (note - MIDI_BASENOTE) as usize;

                        let base_led = btn * 2;
                        if is_on {
                            let color =
                                crate::midi::palette::ABLETON_COLORS.load_at(velocity as usize);
                            match channel {
                                2 | 5 => {
                                    self.cancel_note_off(base_led);
                                    self.cancel_note_off(base_led + 1);
                                    if host_leds[base_led] != color
                                        || host_leds[base_led + 1] != color
                                    {
                                        host_leds[base_led] = color;
                                        host_leds[base_led + 1] = color;
                                        dirty.mark_button(btn);
                                    }
                                }
                                3 | 6 => {
                                    self.cancel_note_off(base_led);
                                    if host_leds[base_led] != color {
                                        host_leds[base_led] = color;
                                        dirty.mark_led(base_led);
                                    }
                                }
                                4 | 7 => {
                                    self.cancel_note_off(base_led + 1);
                                    if host_leds[base_led + 1] != color {
                                        host_leds[base_led + 1] = color;
                                        dirty.mark_led(base_led + 1);
                                    }
                                }
                                _ => {}
                            }
                        } else {
                            // Match OFW: defer clearing briefly so a replacement NoteOn
                            // for the same LED can cancel a transient NoteOff.
                            let now_tick = read_timer_tick();
                            dirty.mark(self.advance_note_offs(host_leds, now_tick));
                            match channel {
                                2 | 5 => {
                                    self.schedule_note_off(base_led);
                                    self.schedule_note_off(base_led + 1);
                                }
                                3 | 6 => self.schedule_note_off(base_led),
                                4 | 7 => self.schedule_note_off(base_led + 1),
                                _ => {}
                            }
                        }
                    }
                }
            }

            if read_any {
                idle_cycles = 0;
            } else if !has_received_data {
                break;
            } else {
                idle_cycles += 1;
                if idle_cycles > IDLE_CYCLES_STABLE {
                    break;
                }
                crate::delay::delay_us(10);
            }
        }

        dirty.mark(self.advance_note_offs(host_leds, read_timer_tick()));
        MidiBatch {
            dirty,
            activity,
            #[cfg(feature = "instrumentation")]
            packets,
        }
    }
}
