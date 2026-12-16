// SPDX-FileCopyrightText: Copyright (c) 2026 MIRANTIS, INC. & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
// THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! Disk boot toggling through the `BootOrder_BootOrder_*` BIOS slots.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

use crate::RedfishError;

/// Models whose disk boot toggling is lab-qualified, as `model_coerce` spells them.
const QUALIFIED_MODELS: &[&str] = &["ThinkSystem_SR680a_V4"];
const SLOT_PREFIX: &str = "BootOrder_BootOrder_";
const INFINITE_BOOT_RETRY: &str = "BootModes_InfiniteBootRetry";
const NETWORK: &str = "Network";
const HARD_DISK: &str = "HardDisk";
const NONE: &str = "None";

pub(super) fn is_qualified(model: &str) -> bool {
    QUALIFIED_MODELS.contains(&crate::model_coerce(model).as_str())
}

/// Is `Network` the first boot order entry, with `HardDisk` present only when `disk` is set?
pub(super) fn is_layout(slots: &[String], disk: bool) -> bool {
    slots.iter().find(|slot| *slot != NONE).map(String::as_str) == Some(NETWORK)
        && slots.iter().any(|slot| slot == HARD_DISK) == disk
}

/// The slots changed to satisfy `is_layout`. `Network` moves to the front, and
/// `HardDisk` is removed, or added after `Network` when missing. Other entries
/// keep their order.
pub(super) fn layout(slots: &[String], disk: bool, url: &str) -> Result<Vec<String>, RedfishError> {
    let mut entries: Vec<&str> = slots
        .iter()
        .map(String::as_str)
        .filter(|slot| ![NONE, NETWORK].contains(slot) && (disk || *slot != HARD_DISK))
        .collect();
    if disk && !entries.contains(&HARD_DISK) {
        entries.insert(0, HARD_DISK);
    }
    entries.insert(0, NETWORK);
    if entries.len() > slots.len() {
        return Err(invalid(url, "no free boot order slot"));
    }
    entries.resize(slots.len(), NONE);
    Ok(entries.into_iter().map(str::to_string).collect())
}

/// Current and pending boot order slots. Fails unless infinite boot retry is
/// on: without it, a host with no disk in the order stops while its DPU is
/// still down.
pub(super) fn validated_slots(
    current: &Map<String, Value>,
    current_url: &str,
    pending: &Map<String, Value>,
    pending_url: &str,
) -> Result<(Vec<String>, Vec<String>), RedfishError> {
    let current_slots = slots(current, current_url)?;
    let pending_slots = slots(pending, pending_url)?;
    if current.get(INFINITE_BOOT_RETRY).and_then(Value::as_str) != Some("Enabled") {
        return Err(invalid(current_url, "infinite boot retry is not enabled"));
    }
    if pending
        .get(INFINITE_BOOT_RETRY)
        .is_some_and(|value| value.as_str() != Some("Enabled"))
    {
        return Err(invalid(pending_url, "infinite boot retry is not enabled"));
    }
    Ok((current_slots, pending_slots))
}

pub(super) fn slot_attributes(slots: &[String]) -> HashMap<String, Value> {
    slots
        .iter()
        .enumerate()
        .map(|(index, slot)| {
            (
                format!("{SLOT_PREFIX}{}", index + 1),
                Value::from(slot.as_str()),
            )
        })
        .collect()
}

fn slots(attributes: &Map<String, Value>, url: &str) -> Result<Vec<String>, RedfishError> {
    let mut indexed = BTreeMap::new();
    for (key, value) in attributes {
        let Some(index) = key.strip_prefix(SLOT_PREFIX) else {
            continue;
        };
        let index: usize = index
            .parse()
            .map_err(|_| invalid(url, &format!("unexpected boot order key {key}")))?;
        let value = value
            .as_str()
            .ok_or_else(|| invalid(url, &format!("{key} is not a string")))?;
        indexed.insert(index, value.to_string());
    }
    if indexed.is_empty() {
        return Err(RedfishError::MissingKey {
            key: format!("{SLOT_PREFIX}1"),
            url: url.to_string(),
        });
    }
    if indexed.keys().copied().ne(1..=indexed.len()) {
        return Err(invalid(
            url,
            "boot order slots are not numbered from 1 without gaps",
        ));
    }
    Ok(indexed.into_values().collect())
}

fn invalid(url: &str, error: &str) -> RedfishError {
    RedfishError::GenericError {
        error: format!("{url}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn attrs(slots: &[&str], retry: Option<&str>) -> Map<String, Value> {
        let mut map: Map<String, Value> = slots
            .iter()
            .enumerate()
            .map(|(i, s)| (format!("{SLOT_PREFIX}{}", i + 1), json!(s)))
            .collect();
        if let Some(retry) = retry {
            map.insert(INFINITE_BOOT_RETRY.to_string(), json!(retry));
        }
        map
    }

    fn owned(slots: &[&str]) -> Vec<String> {
        slots.iter().map(|s| s.to_string()).collect()
    }

    type Slots = &'static [&'static str];

    const BASELINE: &[&str] = &["Network", "USBStorage", "DVDROM", "HardDisk"];
    const DISK_OFF: &[&str] = &["Network", "USBStorage", "DVDROM", "None"];

    #[test]
    fn qualified_models() {
        for (model, expected) in [
            ("ThinkSystem SR680a V4", true),
            ("ThinkSystem SR650 V4", false),
            ("", false),
        ] {
            assert_eq!(is_qualified(model), expected, "{model}");
        }
    }

    #[test]
    fn validated_slots_accepts_and_rejects() {
        let cases = [
            (
                "pending without the retry attribute",
                attrs(BASELINE, Some("Enabled")),
                attrs(BASELINE, None),
                true,
            ),
            (
                "any layout, pending differs",
                attrs(&["HardDisk", "Network", "None", "None"], Some("Enabled")),
                attrs(DISK_OFF, Some("Enabled")),
                true,
            ),
            (
                "no slots",
                attrs(&[], Some("Enabled")),
                attrs(BASELINE, None),
                false,
            ),
            (
                "retry off",
                attrs(BASELINE, Some("Disabled")),
                attrs(BASELINE, None),
                false,
            ),
            (
                "pending retry off",
                attrs(BASELINE, Some("Enabled")),
                attrs(BASELINE, Some("Disabled")),
                false,
            ),
        ];
        for (name, current, pending, ok) in cases {
            assert_eq!(
                validated_slots(&current, "c", &pending, "p").is_ok(),
                ok,
                "{name}"
            );
        }
    }

    #[test]
    fn slots_rejects_malformed_keys_and_values() {
        let mut gap = attrs(&["Network"], Some("Enabled"));
        gap.insert(format!("{SLOT_PREFIX}3"), json!("HardDisk"));
        let mut non_numeric = attrs(&["Network"], None);
        non_numeric.insert(format!("{SLOT_PREFIX}x"), json!("HardDisk"));
        let mut non_string = attrs(&["Network"], None);
        non_string.insert(format!("{SLOT_PREFIX}2"), json!(2));
        for (name, map) in [
            ("gap", gap),
            ("non-numeric", non_numeric),
            ("non-string", non_string),
        ] {
            assert!(slots(&map, "u").is_err(), "{name}");
        }
    }

    #[test]
    fn layout_puts_network_first_and_sets_disk() {
        const DISK_SECOND: &[&str] = &["Network", "HardDisk", "USBStorage", "DVDROM"];
        let cases: [(&str, Slots, bool, Option<Slots>); 6] = [
            ("disk removed", BASELINE, false, Some(DISK_OFF)),
            ("disk kept in place", BASELINE, true, Some(BASELINE)),
            (
                "disk added after network",
                DISK_OFF,
                true,
                Some(DISK_SECOND),
            ),
            (
                "network moved first",
                &["HardDisk", "Network", "USBStorage", "DVDROM"],
                true,
                Some(DISK_SECOND),
            ),
            (
                "network added",
                &["USBStorage", "HardDisk", "None", "None"],
                false,
                Some(&["Network", "USBStorage", "None", "None"]),
            ),
            (
                "no free slot",
                &["Network", "USBStorage", "DVDROM", "CD"],
                true,
                None,
            ),
        ];
        for (name, slots, disk, expected) in cases {
            let result = layout(&owned(slots), disk, "u").ok();
            assert_eq!(result, expected.map(owned), "{name}");
            if let Some(result) = result {
                assert!(is_layout(&result, disk), "{name}");
            }
        }
    }

    #[test]
    fn is_layout_checks_network_first_and_disk() {
        let cases: [(&str, Slots, bool, bool); 4] = [
            ("disk present, wanted off", BASELINE, false, false),
            ("disk absent, wanted on", DISK_OFF, true, false),
            (
                "network not first",
                &["HardDisk", "Network", "None", "None"],
                true,
                false,
            ),
            (
                "empty slot before network",
                &["None", "Network", "HardDisk", "None"],
                true,
                true,
            ),
        ];
        for (name, slots, disk, expected) in cases {
            assert_eq!(is_layout(&owned(slots), disk), expected, "{name}");
        }
    }

    #[test]
    fn slot_attributes_names_every_slot() {
        let body = slot_attributes(&owned(DISK_OFF));
        assert_eq!(body.len(), 4);
        assert_eq!(body[&format!("{SLOT_PREFIX}4")], json!("None"));
    }
}
