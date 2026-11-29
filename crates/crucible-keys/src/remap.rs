//! Per-device key remapping: the pure engine behind the `input-device` config block.
//!
//! A [`RemapSet`] holds one full-takeover table per USB `(vendor, product)`; [`Remapper`] runs
//! every keyboard event through it before the seat sees it. All codes here are Linux **evdev**
//! codes (the compositor converts backend codes, evdev + 8, at its edge).
//!
//! - A key from a **configured** device resolves through its table (the layer's entries
//!   overriding while the layer key is held): a key target forwards the rewritten code, an
//!   action target fires on press and is swallowed, an unmapped key is swallowed. The layer key
//!   itself is swallowed.
//! - A key from any **other** device forwards its own code.
//! - The **press ledger**, keyed per source id and then by original code, records each press's
//!   outcome; the release replays it, whatever the layer or table is by then. A count of held
//!   layer keys per device sits beside it.
//! - The **holder count** per effective code makes the seat see one press/release pair per code
//!   even when two sources hold it (the pad's `KEY_1` and the main keyboard's `1`): a press
//!   forwards only on 0→1, a release only on 1→0. Every keyboard event goes through it.

use std::collections::HashMap;

use crucible_config::{InputDeviceConfig, KeyMapEntry, KeyMapTarget};

use crate::action::{Action, ActionParseError};

/// What a source key resolves to in a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapTarget {
    /// Forward this evdev code instead.
    Key(u16),
    /// Run this action (on press) and swallow the key.
    Action(Action),
}

/// An action string in a device table that does not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("input-device {vendor:04x}:{product:04x}: action `{action}`: {source}")]
pub struct RemapError {
    /// The device's vendor id.
    pub vendor: u16,
    /// The device's product id.
    pub product: u16,
    /// The raw action text.
    pub action: String,
    /// Why it does not parse.
    pub source: ActionParseError,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct DeviceTable {
    base: HashMap<u16, RemapTarget>,
    layer: Option<(u16, HashMap<u16, RemapTarget>)>,
}

/// Compiled tables keyed by `(vendor, product)`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemapSet {
    devices: HashMap<(u16, u16), DeviceTable>,
}

impl RemapSet {
    /// Compiles the config's `input-device` blocks; the first action that does not parse fails
    /// the whole set.
    ///
    /// # Errors
    /// [`RemapError`] naming the device and action.
    pub fn compile(devices: &[InputDeviceConfig]) -> Result<Self, RemapError> {
        let mut out = HashMap::new();
        for device in devices {
            let compile = |maps: &[KeyMapEntry]| -> Result<_, RemapError> {
                maps.iter()
                    .map(|entry| {
                        let target = match &entry.target {
                            KeyMapTarget::Key(code) => RemapTarget::Key(*code),
                            KeyMapTarget::Action(text) => {
                                RemapTarget::Action(text.parse().map_err(|source| RemapError {
                                    vendor: device.vendor,
                                    product: device.product,
                                    action: text.clone(),
                                    source,
                                })?)
                            }
                        };
                        Ok((entry.source, target))
                    })
                    .collect::<Result<HashMap<_, _>, _>>()
            };
            let table = DeviceTable {
                base: compile(&device.maps)?,
                layer: match &device.layer {
                    Some(layer) => Some((layer.key, compile(&layer.maps)?)),
                    None => None,
                },
            };
            out.insert((device.vendor, device.product), table);
        }
        Ok(Self { devices: out })
    }

    /// The set to use for `devices`: compiled, or on a [`RemapError`] `current` kept as a whole
    /// and the error returned for logging (the shape of the compositor's `plan_bindings`).
    #[must_use]
    pub fn compile_or_keep(
        current: &RemapSet,
        devices: &[InputDeviceConfig],
    ) -> (RemapSet, Option<RemapError>) {
        match Self::compile(devices) {
            Ok(next) => (next, None),
            Err(err) => (current.clone(), Some(err)),
        }
    }

    /// Whether no device is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }
}

/// What the compositor does with one key event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemapOutcome {
    /// Hand this evdev code to the seat (with the event's own state).
    Forward(u16),
    /// Run this action; the key is swallowed.
    Action(Action),
    /// Drop the event.
    Swallow,
}

/// A press's recorded outcome, replayed by its release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    /// Forwarded as this effective code (counted in the holders).
    Forward(u16),
    /// Swallowed (unmapped, or an action).
    Swallow,
    /// The layer key of this device.
    Layer((u16, u16)),
}

/// The stateful resolver: the current [`RemapSet`], the press ledger and the holder counts.
#[derive(Debug, Clone, Default)]
pub struct Remapper {
    set: RemapSet,
    /// Per source id (an entry exists only while it holds a key): original code -> outcome.
    ledger: HashMap<String, HashMap<u16, Recorded>>,
    holders: HashMap<u16, u32>,
    /// Held layer keys per device (across all its sources).
    layers_held: HashMap<(u16, u16), u32>,
}

impl Remapper {
    /// An empty remapper (every key forwards unchanged).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current table set.
    #[must_use]
    pub fn remaps(&self) -> &RemapSet {
        &self.set
    }

    /// Swaps in a new table set. The ledger and holder counts survive, so a key held across a
    /// reload still releases as it was pressed.
    pub fn set_remaps(&mut self, set: RemapSet) {
        self.set = set;
    }

    /// Forgets every ledger entry of `source` (a removed device), keeping the holder and layer
    /// counts in step, so a reused source id inherits no held key or layer.
    pub fn remove_source(&mut self, source: &str) {
        let Some(entries) = self.ledger.remove(source) else {
            return;
        };
        for rec in entries.into_values() {
            self.release_recorded(rec);
        }
    }

    fn layer_held(&self, device: (u16, u16)) -> bool {
        self.layers_held.contains_key(&device)
    }

    /// Drops one recorded press from the counts; true when it was a forward whose code's
    /// holders reached zero.
    fn release_recorded(&mut self, rec: Recorded) -> bool {
        match rec {
            Recorded::Forward(code) => release_count(&mut self.holders, code),
            Recorded::Layer(device) => {
                release_count(&mut self.layers_held, device);
                false
            }
            Recorded::Swallow => false,
        }
    }

    /// Resolves one key event: `source` is the event-source identity (libinput sysname),
    /// `selector` the device's `(vendor, product)` if known, `code` the evdev code.
    pub fn process(
        &mut self,
        source: &str,
        selector: Option<(u16, u16)>,
        code: u16,
        pressed: bool,
    ) -> RemapOutcome {
        if !pressed {
            let (recorded, emptied) = match self.ledger.get_mut(source) {
                Some(entries) => (entries.remove(&code), entries.is_empty()),
                None => (None, false),
            };
            if emptied {
                self.ledger.remove(source);
            }
            return match recorded {
                Some(rec @ Recorded::Forward(eff)) => {
                    if self.release_recorded(rec) {
                        RemapOutcome::Forward(eff)
                    } else {
                        RemapOutcome::Swallow
                    }
                }
                Some(rec) => {
                    self.release_recorded(rec);
                    RemapOutcome::Swallow
                }
                // A release with no recorded press (held before startup): an unconfigured
                // device's key forwards as before unless another source holds the code.
                None => {
                    let configured = selector.is_some_and(|s| self.set.devices.contains_key(&s));
                    if configured || self.holders.contains_key(&code) {
                        RemapOutcome::Swallow
                    } else {
                        RemapOutcome::Forward(code)
                    }
                }
            };
        }
        // A repeated press (no release in between) changes nothing.
        if self
            .ledger
            .get(source)
            .is_some_and(|entries| entries.contains_key(&code))
        {
            return RemapOutcome::Swallow;
        }
        let device = selector.filter(|s| self.set.devices.contains_key(s));
        let (recorded, outcome) = match device {
            None => (Recorded::Forward(code), None),
            Some(device) => {
                let table = &self.set.devices[&device];
                match &table.layer {
                    Some((key, _)) if *key == code => (Recorded::Layer(device), None),
                    layer => {
                        let target = layer
                            .as_ref()
                            .filter(|_| self.layer_held(device))
                            .and_then(|(_, maps)| maps.get(&code))
                            .or_else(|| table.base.get(&code));
                        match target {
                            Some(RemapTarget::Key(eff)) => (Recorded::Forward(*eff), None),
                            Some(RemapTarget::Action(action)) => (
                                Recorded::Swallow,
                                Some(RemapOutcome::Action(action.clone())),
                            ),
                            None => (Recorded::Swallow, None),
                        }
                    }
                }
            }
        };
        // Allocates the source's id only on its first held key.
        match self.ledger.get_mut(source) {
            Some(entries) => {
                entries.insert(code, recorded);
            }
            None => {
                self.ledger
                    .insert(source.to_string(), HashMap::from([(code, recorded)]));
            }
        }
        if let Recorded::Layer(device) = recorded {
            *self.layers_held.entry(device).or_insert(0) += 1;
        }
        if let Some(outcome) = outcome {
            return outcome;
        }
        match recorded {
            Recorded::Forward(eff) => {
                let n = self.holders.entry(eff).or_insert(0);
                *n += 1;
                if *n == 1 {
                    RemapOutcome::Forward(eff)
                } else {
                    RemapOutcome::Swallow
                }
            }
            _ => RemapOutcome::Swallow,
        }
    }
}

/// Decrements `key`'s count, removing it at zero; true when it reached zero.
fn release_count<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, u32>, key: K) -> bool {
    match counts.get_mut(&key) {
        Some(n) if *n > 1 => {
            *n -= 1;
            false
        }
        Some(_) => {
            counts.remove(&key);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RemapOutcome::{Forward, Swallow};

    const PAD: (u16, u16) = (0x1532, 0x0207);
    // evdev codes.
    const GRAVE: u16 = 41;
    const K1: u16 = 2;
    const K2: u16 = 3;
    const K3: u16 = 4;
    const K4: u16 = 5;
    const K5: u16 = 6;
    const K6: u16 = 7;
    const K7: u16 = 8;
    const K8: u16 = 9;
    const K9: u16 = 10;
    const K0: u16 = 11;
    const TAB: u16 = 15;
    const Q: u16 = 16;
    const W: u16 = 17;
    const E: u16 = 18;
    const R: u16 = 19;
    const A: u16 = 30;
    const SPACE: u16 = 57;
    const ENTER: u16 = 28;
    const LEFTALT: u16 = 56;
    const LEFTMETA: u16 = 125;
    const UP: u16 = 103;
    const DOWN: u16 = 108;
    const LEFT: u16 = 105;
    const RIGHT: u16 = 106;

    const PAD_SOURCES: [u16; 10] = [GRAVE, K1, K2, K3, K4, TAB, Q, W, E, R];
    const DIGITS: [u16; 10] = [K1, K2, K3, K4, K5, K6, K7, K8, K9, K0];

    use crucible_config::InputDeviceLayer;

    fn key(src: u16, dst: u16) -> KeyMapEntry {
        KeyMapEntry {
            source: src,
            target: KeyMapTarget::Key(dst),
        }
    }

    fn action(src: u16, text: &str) -> KeyMapEntry {
        KeyMapEntry {
            source: src,
            target: KeyMapTarget::Action(text.into()),
        }
    }

    fn arrows_and_enter() -> Vec<KeyMapEntry> {
        vec![
            key(UP, UP),
            key(DOWN, DOWN),
            key(LEFT, LEFT),
            key(RIGHT, RIGHT),
            key(SPACE, ENTER),
        ]
    }

    /// The docs' starting mapping.
    fn starting() -> InputDeviceConfig {
        let mut maps: Vec<_> = PAD_SOURCES
            .iter()
            .zip(DIGITS)
            .map(|(s, d)| key(*s, d))
            .collect();
        maps.extend(arrows_and_enter());
        maps.push(key(LEFTALT, LEFTMETA));
        InputDeviceConfig {
            vendor: PAD.0,
            product: PAD.1,
            maps,
            layer: None,
        }
    }

    /// The docs' reversed variant.
    fn reversed() -> InputDeviceConfig {
        let mut maps: Vec<_> = PAD_SOURCES
            .iter()
            .zip(DIGITS)
            .enumerate()
            .map(|(i, (s, _))| action(*s, &format!("slot {}", (i + 1) % 10)))
            .collect();
        maps.extend(arrows_and_enter());
        let layer = PAD_SOURCES
            .iter()
            .zip(DIGITS)
            .map(|(s, d)| key(*s, d))
            .collect();
        InputDeviceConfig {
            vendor: PAD.0,
            product: PAD.1,
            maps,
            layer: Some(InputDeviceLayer {
                key: LEFTALT,
                maps: layer,
            }),
        }
    }

    fn remapper(spec: InputDeviceConfig) -> Remapper {
        let mut r = Remapper::new();
        r.set_remaps(RemapSet::compile(&[spec]).unwrap());
        r
    }

    fn tap(r: &mut Remapper, src: &str, sel: Option<(u16, u16)>, code: u16) -> [RemapOutcome; 2] {
        [
            r.process(src, sel, code, true),
            r.process(src, sel, code, false),
        ]
    }

    #[test]
    fn unconfigured_device_passes_through() {
        let mut r = remapper(starting());
        assert_eq!(
            tap(&mut r, "event3", Some((1, 2)), A),
            [Forward(A), Forward(A)]
        );
        assert_eq!(
            tap(&mut r, "event3", None, GRAVE),
            [Forward(GRAVE), Forward(GRAVE)]
        );
        let mut empty = Remapper::new();
        assert_eq!(
            tap(&mut empty, "e", Some(PAD), GRAVE),
            [Forward(GRAVE), Forward(GRAVE)]
        );
    }

    #[test]
    fn unmapped_key_is_swallowed_and_key_maps_rewrite() {
        let mut r = remapper(starting());
        assert_eq!(tap(&mut r, "pad", Some(PAD), A), [Swallow, Swallow]);
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), GRAVE),
            [Forward(K1), Forward(K1)]
        );
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), SPACE),
            [Forward(ENTER), Forward(ENTER)]
        );
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), LEFTALT),
            [Forward(LEFTMETA), Forward(LEFTMETA)]
        );
    }

    #[test]
    fn starting_table_maps_every_documented_key() {
        let mut r = remapper(starting());
        for (s, d) in PAD_SOURCES.iter().zip(DIGITS) {
            assert_eq!(tap(&mut r, "pad", Some(PAD), *s), [Forward(d), Forward(d)]);
        }
        for arrow in [UP, DOWN, LEFT, RIGHT] {
            assert_eq!(
                tap(&mut r, "pad", Some(PAD), arrow),
                [Forward(arrow), Forward(arrow)]
            );
        }
    }

    #[test]
    fn action_fires_on_press_only_and_layer_overrides() {
        let mut r = remapper(reversed());
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), GRAVE),
            [RemapOutcome::Action(Action::Slot(1)), Swallow]
        );
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), R),
            [RemapOutcome::Action(Action::Slot(0)), Swallow]
        );
        // The layer key (on another node of the same device) is swallowed and enables the layer.
        assert_eq!(r.process("pad-b", Some(PAD), LEFTALT, true), Swallow);
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), GRAVE),
            [Forward(K1), Forward(K1)]
        );
        assert_eq!(tap(&mut r, "pad", Some(PAD), R), [Forward(K0), Forward(K0)]);
        // Keys the layer does not list fall back to the base table.
        assert_eq!(
            tap(&mut r, "pad", Some(PAD), SPACE),
            [Forward(ENTER), Forward(ENTER)]
        );
        assert_eq!(r.process("pad-b", Some(PAD), LEFTALT, false), Swallow);
        assert_eq!(
            r.process("pad", Some(PAD), Q, true),
            RemapOutcome::Action(Action::Slot(7))
        );
    }

    #[test]
    fn release_pairs_with_press_across_layer_change() {
        let mut r = remapper(reversed());
        r.process("pad", Some(PAD), LEFTALT, true);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        r.process("pad", Some(PAD), LEFTALT, false);
        // Layer gone: the release still replays the press's outcome.
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Forward(K1));
        // And the other way round: pressed as an action, released after the layer engaged.
        assert_eq!(
            r.process("pad", Some(PAD), GRAVE, true),
            RemapOutcome::Action(Action::Slot(1))
        );
        r.process("pad", Some(PAD), LEFTALT, true);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Swallow);
    }

    #[test]
    fn release_pairs_with_press_across_table_reload() {
        let mut r = remapper(starting());
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        r.set_remaps(RemapSet::compile(&[reversed()]).unwrap());
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Forward(K1));
        r.set_remaps(RemapSet::default());
        // Unconfigured now: a press recorded as swallowed still releases swallowed.
        let mut r = remapper(starting());
        r.process("pad", Some(PAD), A, true);
        r.set_remaps(RemapSet::default());
        assert_eq!(r.process("pad", Some(PAD), A, false), Swallow);
    }

    #[test]
    fn seat_code_ownership_regression() {
        // Pad Super+1 held; the main keyboard presses and releases 1; the pad releases. The seat
        // sees exactly one press and one release per effective code.
        let mut r = remapper(starting());
        let kbd = Some((0x046d, 0xc31c));
        assert_eq!(
            r.process("pad", Some(PAD), LEFTALT, true),
            Forward(LEFTMETA)
        );
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        assert_eq!(r.process("kbd", kbd, K1, true), Swallow);
        assert_eq!(r.process("kbd", kbd, K1, false), Swallow);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Forward(K1));
        // Real Super held while the pad's Super is pressed and released.
        assert_eq!(r.process("kbd", kbd, LEFTMETA, true), Swallow);
        assert_eq!(r.process("pad", Some(PAD), LEFTALT, false), Swallow);
        assert_eq!(r.process("kbd", kbd, LEFTMETA, false), Forward(LEFTMETA));
        assert!(r.holders.is_empty() && r.ledger.is_empty());
    }

    #[test]
    fn repeated_press_and_orphan_release() {
        let mut r = remapper(starting());
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Swallow);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Forward(K1));
        // A release never pressed: a configured device swallows, another device forwards.
        assert_eq!(r.process("pad", Some(PAD), GRAVE, false), Swallow);
        assert_eq!(r.process("kbd", None, A, false), Forward(A));
    }

    #[test]
    fn removed_source_drops_its_entries_and_layer() {
        let mut r = remapper(reversed());
        r.process("pad", Some(PAD), LEFTALT, true);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        r.remove_source("pad");
        assert!(r.holders.is_empty() && r.ledger.is_empty());
        // The reused id holds no layer.
        assert_eq!(
            r.process("pad", Some(PAD), GRAVE, true),
            RemapOutcome::Action(Action::Slot(1))
        );
    }

    #[test]
    fn device_removal_mid_press_keeps_other_holders_and_layers() {
        let mut r = remapper(reversed());
        let kbd = Some((0x046d, 0xc31c));
        // The pad holds its layer on two nodes and K1 (via the layer); the keyboard holds K1 too.
        r.process("pad-b", Some(PAD), LEFTALT, true);
        r.process("pad", Some(PAD), LEFTALT, true);
        assert_eq!(r.process("pad", Some(PAD), GRAVE, true), Forward(K1));
        assert_eq!(r.process("kbd", kbd, K1, true), Swallow);
        assert_eq!(r.holders.get(&K1), Some(&2));
        assert_eq!(r.layers_held.get(&PAD), Some(&2));
        r.remove_source("pad");
        assert_eq!(r.holders.get(&K1), Some(&1));
        assert_eq!(r.layers_held.get(&PAD), Some(&1));
        assert!(!r.ledger.contains_key("pad"));
        // The other node still holds the layer; the keyboard's release is the last K1 holder.
        assert_eq!(tap(&mut r, "pad", Some(PAD), R), [Forward(K0), Forward(K0)]);
        assert_eq!(r.process("kbd", kbd, K1, false), Forward(K1));
        r.remove_source("pad-b");
        assert!(r.holders.is_empty() && r.layers_held.is_empty() && r.ledger.is_empty());
    }

    #[test]
    fn bad_action_fails_compile_and_none_is_rejected() {
        for bad in ["none", "frobnicate", "slot 12"] {
            let spec = InputDeviceConfig {
                vendor: PAD.0,
                product: PAD.1,
                maps: vec![action(A, bad)],
                layer: None,
            };
            let err = RemapSet::compile(&[spec]).unwrap_err();
            assert_eq!(err.action, bad);
            assert!(err.to_string().contains("1532:0207"), "{err}");
        }
    }
}
