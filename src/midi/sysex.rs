//! SysEx Parser for high-speed commands and device identification.

use crate::led::{Color, DirtyPorts, TOTAL_LEDS};
use crate::midi::fastled;

pub const MIDI_MAX_SYSEX: usize = 192;

// ── Main parser state ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Begin,
    CheckMid,
    Invalid,
    NonRealtime,
    Djtt,
    List6F,
    Compressed5F,
}

// ── Parser ────────────────────────────────────────────────────────────────────

pub struct SysExParser {
    state: State,
    buffer: [u8; MIDI_MAX_SYSEX],
    length: usize,
}

impl SysExParser {
    pub const fn new() -> Self {
        Self {
            state: State::Begin,
            buffer: [0; MIDI_MAX_SYSEX],
            length: 0,
        }
    }

    /// Process a raw 4-byte USB MIDI Event Packet containing SysEx data.
    /// Returns which LED ports were modified and require a redraw.
    pub fn process_packet(
        &mut self,
        packet: &[u8; 4],
        host_leds: &mut [Color; TOTAL_LEDS],
    ) -> DirtyPorts {
        let cin = packet[0] & 0x0F;
        let mut dirty = DirtyPorts::NONE;

        match cin {
            0x4 => self.handle_3sc(packet),
            0x5 => self.handle_end(packet, 1, host_leds, &mut dirty),
            0x6 => self.handle_end(packet, 2, host_leds, &mut dirty),
            0x7 => self.handle_end(packet, 3, host_leds, &mut dirty),
            _ => {}
        }

        dirty
    }

    fn handle_3sc(&mut self, packet: &[u8; 4]) {
        let (d1, d2, d3) = (packet[1], packet[2], packet[3]);

        match (self.state, d1, d2, d3) {
            (State::Begin, _, _, _) => {
                self.length = 0;
                self.state = match (d1, d2, d3) {
                    (0xF0, 0x7E, 0x7F) => State::NonRealtime,
                    (0xF0, 0x00, 0x01) => State::CheckMid,
                    (0xF0, 0x6F, _) => {
                        self.push(d3);
                        State::List6F
                    }
                    (0xF0, 0x5F, _) => {
                        self.push(d3);
                        State::Compressed5F
                    }
                    _ => State::Invalid,
                };
            }
            (State::CheckMid, 0x79, _, _) => {
                self.push(d2);
                self.push(d3);
                self.state = State::Djtt;
            }
            (State::CheckMid, _, _, _) => self.state = State::Invalid,
            (s, _, _, _) if s != State::Invalid => {
                self.push(d1);
                self.push(d2);
                self.push(d3);
            }
            _ => {}
        }
    }

    fn handle_end(
        &mut self,
        packet: &[u8; 4],
        valid_bytes: usize,
        host_leds: &mut [Color; TOTAL_LEDS],
        dirty: &mut DirtyPorts,
    ) {
        // Single-packet shorthand: F0 6E F7 = clear all LEDs
        if self.state == State::Begin {
            if valid_bytes == 3 && packet[1] == 0xF0 && packet[2] == 0x6E {
                dirty.mark(fastled::fastrgb_clear(host_leds));
            }
            return;
        }

        match self.state {
            State::CheckMid => {
                self.state = if packet[1] == 0x79 {
                    if valid_bytes >= 2 {
                        self.push(packet[2]);
                    }
                    if valid_bytes == 3 {
                        self.push(packet[3]);
                    }
                    State::Djtt
                } else {
                    State::Invalid
                };
            }
            s if s != State::Invalid => {
                if valid_bytes >= 1 {
                    self.push(packet[1]);
                }
                if valid_bytes >= 2 {
                    self.push(packet[2]);
                }
                if valid_bytes == 3 {
                    self.push(packet[3]);
                }
            }
            _ => {}
        }

        if self.state != State::Invalid {
            self.dispatch(host_leds, dirty);
        }

        self.state = State::Begin;
        self.length = 0;
    }

    const fn push(&mut self, byte: u8) {
        if self.length < MIDI_MAX_SYSEX {
            self.buffer[self.length] = byte;
            self.length += 1;
        } else {
            self.state = State::Invalid;
        }
    }

    fn dispatch(&self, host_leds: &mut [Color; TOTAL_LEDS], dirty: &mut DirtyPorts) {
        let payload = &self.buffer[0..self.length.saturating_sub(1)]; // Exclude trailing F7

        match self.state {
            State::NonRealtime => {
                // Device identity inquiry — respond with DJTT MF64 identity
                if payload.len() >= 2 && payload[0] == 0x06 && payload[1] == 0x01 {
                    let response = [
                        0xF0, 0x7E, 0x7F, 0x06, 0x02, 0x00, 0x01,
                        0x79, // DJTT manufacturer ID
                        0x06, 0x00, // Family
                        0x01, 0x00, // Model
                        0x30, 0x24, // Year MSB, LSB
                        0x03, // Month
                        0x20, // Day
                        0xF7,
                    ];
                    crate::usb::midi::send_sysex(&response);
                }
            }
            State::List6F => {
                dirty.mark(fastled::fastrgb_list(payload, host_leds));
            }
            State::Compressed5F => {
                dirty.mark(fastled::fastrgb_decompress(payload, host_leds));
            }
            _ => {}
        }
    }
}
