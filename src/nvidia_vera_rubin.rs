/*
 * SPDX-FileCopyrightText: Copyright (c) 2025 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: MIT
 *
 * Permission is hereby granted, free of charge, to any person obtaining a
 * copy of this software and associated documentation files (the "Software"),
 * to deal in the Software without restriction, including without limitation
 * the rights to use, copy, modify, merge, publish, distribute, sublicense,
 * and/or sell copies of the Software, and to permit persons to whom the
 * Software is furnished to do so, subject to the following conditions:
 *
 * The above copyright notice and this permission notice shall be included in
 * all copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 * IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 * FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL
 * THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 * LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
 * FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
 * DEALINGS IN THE SOFTWARE.
 *
 */
use crate::{Chassis, EnabledDisabled, REDFISH_ENDPOINT};
use regex::Regex;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::fmt::Display;
use std::sync::OnceLock;
use std::{collections::HashMap, path::Path, time::Duration};
use tokio::fs::File;

use crate::model::component_integrity::RegexToFirmwareIdOptions;
use crate::model::sensor::{GPUSensors, Sensor, Sensors};
use crate::model::service_root::RedfishVendor;
use crate::model::storage::DriveCollection;
use crate::model::system::{MELLANOX_DPU_DEVICE_IDS_HEX, MELLANOX_VENDOR_ID_HEX};
use crate::model::task::Task;
use crate::model::thermal::Fan;
use crate::model::update_service::ComponentType;
use crate::{
    jsonmap,
    model::{
        boot::{BootOverride, BootSourceOverrideEnabled, BootSourceOverrideTarget},
        power::{Power, PowerSupply, Voltages},
        sel::{LogEntry, LogEntryCollection},
        thermal::{LeakDetector, Temperature, TemperaturesOemNvidia, Thermal},
        BootOption,
    },
    standard::RedfishStandard,
    BiosProfileType, NetworkDeviceFunction, Redfish, RedfishError,
};
use crate::{MachineSetupDiff, MachineSetupStatus};

const UEFI_PASSWORD_NAME: &str = "AdminPassword";
/// Ingrasys trays' AMI BIOS takes the standard UEFI password name.
const INGRASYS_UEFI_PASSWORD_NAME: &str = "AdministratorPassword";
/// Ingrasys trays' AMI BIOS names the TPM setting this. BIOS
/// Q31IG_06.07.01.08_03A0 lists it in its registry but does not report it, so
/// it is only expected where the BIOS reports it.
const INGRASYS_TPM_ATTR: &str = "TPMSecurityDeviceSupport";

/// Number of CX NICs on a Vera Rubin Astra tray. Valid NIC indices are `0..VR_ASTRA_NIC_COUNT`.
const VR_ASTRA_NIC_COUNT: u8 = 8;

pub struct Bmc {
    s: RedfishStandard,
}

impl Bmc {
    pub fn new(s: RedfishStandard) -> Result<Bmc, RedfishError> {
        Ok(Bmc { s })
    }
}

#[derive(Copy, Clone)]
pub enum BootOptionName {
    Http,
    Pxe,
    Hdd,
}

impl BootOptionName {
    fn to_string(self) -> &'static str {
        match self {
            BootOptionName::Http => "UEFI HTTPv4",
            BootOptionName::Pxe => "UEFI PXEv4",
            BootOptionName::Hdd => "HD(",
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Copy, Clone, Eq, PartialEq)]
enum BootOptionMatchField {
    DisplayName,
    UefiDevicePath,
}

fn boot_order_entry_reference(entry: &str) -> &str {
    crate::model::boot::boot_order_entry_reference(entry)
}

fn dpu_http_boot_display_name_matches(display_name: &str, boot_option_name: &str) -> bool {
    // Vera Rubin firmware can expose duplicate HTTP entries such as
    // "UEFI HTTPv4 (MAC:…)" and "UEFI HTTPv4 (MAC:…) 2"; prefix match is ambiguous.
    display_name == boot_option_name
}

/// The DPU's HTTP boot option for `boot_interface_mac` among `options`: the
/// one NVIDIA firmware names after the MAC, otherwise one whose UEFI device
/// path is IPv4 HTTP through it, as AMI firmware on Ingrasys trays names the
/// option after the adapter instead.
fn dpu_http_boot_option<'a>(
    options: impl IntoIterator<Item = &'a BootOption> + Clone,
    boot_interface_mac: &str,
) -> Option<&'a BootOption> {
    let mac = boot_interface_mac.replace(':', "").to_uppercase();
    let name = format!("{} (MAC:{mac})", BootOptionName::Http.to_string());
    options
        .clone()
        .into_iter()
        .find(|option| dpu_http_boot_display_name_matches(&option.display_name, &name))
        .or_else(|| {
            options.into_iter().find(|option| {
                option
                    .uefi_device_path
                    .as_deref()
                    .is_some_and(|path| crate::HttpBootFamily::Ipv4.matches_device_path(path, &mac))
            })
        })
}

fn promote_boot_order_entry_first(
    boot_order: &mut Vec<String>,
    target_reference: &str,
) -> Result<(), RedfishError> {
    if crate::model::boot::promote_boot_order_entry_first(boot_order, target_reference) {
        Ok(())
    } else {
        Err(RedfishError::GenericError {
            error: format!("Boot option {target_reference} is not present in BootOrder"),
        })
    }
}

/// Remove every DPU from the OpRomDisabledDevices list
fn op_rom_disabled_devices_without_dpus(current: &str) -> String {
    current
        .split_whitespace()
        .filter(|token| !op_rom_device_is_dpu(token))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strip a leading `0X` prefix from an already-uppercased hex string.
fn strip_hex_prefix(value: &str) -> &str {
    value.trim_start_matches("0X")
}

fn op_rom_device_is_dpu(token: &str) -> bool {
    let upper = token.to_uppercase();
    let normalized = strip_hex_prefix(&upper);
    let vendor = strip_hex_prefix(MELLANOX_VENDOR_ID_HEX);
    let Some(device) = normalized.strip_prefix(vendor) else {
        return false;
    };
    MELLANOX_DPU_DEVICE_IDS_HEX
        .iter()
        .any(|id| strip_hex_prefix(id) == device)
}

impl BootOptionMatchField {
    #[allow(dead_code)]
    fn to_string(self) -> &'static str {
        match self {
            BootOptionMatchField::DisplayName => "Display Name",
            BootOptionMatchField::UefiDevicePath => "Uefi Device Path",
        }
    }
}

impl Display for BootOptionMatchField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self, f)
    }
}

// Supported component to firmware mapping.
// GPU, Source: HGX_IRoT_GPU_X Target: HGX_FW_GPU_X
fn get_component_integrity_id_to_firmware_inventory_id_options(
) -> Result<&'static Vec<RegexToFirmwareIdOptions>, RedfishError> {
    static RE: OnceLock<Result<Vec<RegexToFirmwareIdOptions>, String>> = OnceLock::new();
    RE.get_or_init(|| {
        Ok(vec![RegexToFirmwareIdOptions {
            id_prefix: "HGX_FW_",
            // Assuming our static pattern is good, this is probably
            // safe, but still check for an error instead of unwrapping.
            pattern: Regex::new(r"HGX_IRoT_(GPU_\d+)").map_err(|e| e.to_string())?,
        }])
    })
    .as_ref()
    .map_err(|e| RedfishError::GenericError {
        error: format!("Failed to compile regex: {}", e),
    })
}
impl Redfish for Bmc {
    fn std_redfish(&self) -> &RedfishStandard {
        &self.s
    }
    fn get_firmware<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::RedfishFuture<
        'a,
        Result<crate::model::software_inventory::SoftwareInventory, RedfishError>,
    > {
        Box::pin(async move {
            let mut inv = self.s.get_firmware(id).await?;
            // BMC firmware gets prepended with "GB200Nvl-", (L, not 1!) so trim that off when we see it.
            inv.version = inv.version.map(|x| {
                x.strip_prefix("GB200Nvl-")
                    .unwrap_or(x.as_str())
                    .to_string()
            });
            Ok(inv)
        })
    }

    fn get_power_metrics<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<crate::Power, RedfishError>> {
        Box::pin(async move {
            let mut voltages = Vec::new();
            let mut power_supplies = Vec::new();
            // gb200 bianca has empty PowerSupplies on several chassis items
            // for now assemble power supply details from PDB_0 chassis entries
            let mut url = "Chassis/PDB_0".to_string();
            let (_status_code, pdb): (StatusCode, PowerSupply) = self.s.client.get(&url).await?;
            let mut hsc0 = pdb.clone();
            let mut hsc1 = pdb.clone();
            // voltage sensors are on several chassis items under sensors
            let chassis_all = self.s.get_chassis_all().await?;
            for chassis_id in chassis_all {
                url = format!("Chassis/{}", chassis_id);
                let (_status_code, chassis): (StatusCode, Chassis) =
                    self.s.client.get(&url).await?;
                if chassis.sensors.is_none() {
                    continue;
                }
                // walk through all Chassis/*/Sensors/ for voltage and PDB_0 for power supply details
                url = format!("Chassis/{}/Sensors", chassis_id);
                let (_status_code, sensors): (StatusCode, Sensors) =
                    self.s.client.get(&url).await?;
                for sensor in sensors.members {
                    if chassis_id == *"PDB_0" {
                        // get amps and watts for power supply
                        if sensor.odata_id.contains("HSC_0_Pwr") {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, t): (StatusCode, Sensor) =
                                self.s.client.get(&url).await?;
                            hsc0.last_power_output_watts = t.reading;
                            hsc0.power_output_watts = t.reading;
                            hsc0.power_capacity_watts = t.reading_range_max;
                        }
                        if sensor.odata_id.contains("HSC_0_Cur") {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, t): (StatusCode, Sensor) =
                                self.s.client.get(&url).await?;
                            hsc0.power_output_amps = t.reading;
                        }
                        if sensor.odata_id.contains("HSC_1_Pwr") {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, t): (StatusCode, Sensor) =
                                self.s.client.get(&url).await?;
                            hsc1.last_power_output_watts = t.reading;
                            hsc1.power_output_watts = t.reading;
                            hsc1.power_capacity_watts = t.reading_range_max;
                        }
                        if sensor.odata_id.contains("HSC_1_Cur") {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, t): (StatusCode, Sensor) =
                                self.s.client.get(&url).await?;
                            hsc1.power_output_amps = t.reading;
                        }
                    }
                    // now all voltage sensors in all chassis
                    if !sensor.odata_id.contains("Volt") {
                        continue;
                    }
                    url = sensor
                        .odata_id
                        .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                    let (_status_code, t): (StatusCode, Sensor) = self.s.client.get(&url).await?;
                    let sensor: Voltages = Voltages::from(t);
                    voltages.push(sensor);
                }
            }

            power_supplies.push(hsc0);
            power_supplies.push(hsc1);
            let power = Power {
                odata: None,
                id: "Power".to_string(),
                name: "Power".to_string(),
                power_control: vec![],
                power_supplies: Some(power_supplies),
                voltages: Some(voltages),
                redundancy: None,
            };
            Ok(power)
        })
    }

    fn power<'a>(
        &'a self,
        action: crate::SystemPowerControl,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            if action == crate::SystemPowerControl::ACPowercycle {
                let args: HashMap<String, String> =
                    HashMap::from([("ResetType".to_string(), "AuxPowerCycle".to_string())]);
                return self
                    .s
                    .client
                    .post(
                        "Chassis/BMC_0/Actions/Oem/NvidiaChassis.AuxPowerReset",
                        args,
                    )
                    .await
                    .map(|_status_code| ());
            }

            self.s.power(action).await
        })
    }

    fn ac_powercycle_supported_by_power(&self) -> bool {
        true
    }

    fn get_thermal_metrics<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<crate::Thermal, RedfishError>> {
        Box::pin(async move {
            let mut temperatures = Vec::new();
            let mut fans = Vec::new();
            let mut leak_detectors = Vec::new();

            // gb200 bianca has temperature sensors in several chassis items
            let chassis_all = self.s.get_chassis_all().await?;
            for chassis_id in chassis_all {
                let mut url = format!("Chassis/{}", chassis_id);
                let (_status_code, chassis): (StatusCode, Chassis) =
                    self.s.client.get(&url).await?;
                if chassis.thermal_subsystem.is_some() {
                    url = format!("Chassis/{}/ThermalSubsystem/ThermalMetrics", chassis_id);
                    let (_status_code, temps): (StatusCode, TemperaturesOemNvidia) =
                        self.s.client.get(&url).await?;
                    if let Some(temp) = temps.temperature_readings_celsius {
                        for t in temp {
                            let sensor: Temperature = Temperature::from(t);
                            temperatures.push(sensor);
                        }
                    }
                    // currently the gb200 bianca board we have uses liquid cooling
                    // walk through leak detection sensors and add those
                    url = format!(
                        "Chassis/{}/ThermalSubsystem/LeakDetection/LeakDetectors",
                        chassis_id
                    );

                    let res: Result<(StatusCode, Sensors), RedfishError> =
                        self.s.client.get(&url).await;

                    if let Ok((_, sensors)) = res {
                        for sensor in sensors.members {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, l): (StatusCode, LeakDetector) =
                                self.s.client.get(&url).await?;
                            leak_detectors.push(l);
                        }
                    }
                }
                if chassis.sensors.is_some() {
                    // Special handling for GB200s that may not have all their drives installed but still have sensors
                    if let Some(backplane_num) = chassis_id.strip_prefix("StorageBackplane_") {
                        url = format!("Chassis/{}/Drives", chassis_id);

                        // Fetch drives and find their respective sensor
                        if let Ok((_status_code, drives)) =
                            self.s.client.get::<DriveCollection>(&url).await
                        {
                            for sensor in drives
                                .members
                                .iter()
                                .filter_map(|drive| {
                                    // Extract drive slot ID: "/path/NVMe_SSD_200" -> "200" -> 200
                                    let drive_id = drive
                                        .odata_id
                                        .split('/')
                                        .next_back()?
                                        .split('_')
                                        .next_back()?
                                        .parse::<u32>()
                                        .ok()?;

                                    Some((drive_id % 4, backplane_num))
                                })
                                .map(|(sensor_index, backplane)| {
                                    format!(
                                        "Chassis/{}/Sensors/StorageBackplane_{}_SSD_{}_Temp_0",
                                        chassis_id, backplane, sensor_index
                                    )
                                })
                            {
                                // Fetch sensor and add to temperatures if successful
                                if let Ok((_status_code, sensor_data)) =
                                    self.s.client.get::<Sensor>(&sensor).await
                                {
                                    temperatures.push(Temperature::from(sensor_data));
                                }
                            }
                        }
                    } else {
                        // walk through Chassis/*/Sensors/*/*Temp*/
                        url = format!("Chassis/{}/Sensors", chassis_id);
                        let (_status_code, sensors): (StatusCode, Sensors) =
                            self.s.client.get(&url).await?;
                        for sensor in sensors.members {
                            if !sensor.odata_id.contains("Temp") {
                                continue;
                            }
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, t): (StatusCode, Sensor) =
                                self.s.client.get(&url).await?;
                            let sensor: Temperature = Temperature::from(t);
                            temperatures.push(sensor);
                        }
                    }
                }

                // gb200 has fans under chassis sensors instead of thermal like other vendors, look for them in Chassis_0
                if chassis_id == *"Chassis_0" {
                    url = format!("Chassis/{}/Sensors", chassis_id);
                    let (_status_code, sensors): (StatusCode, Sensors) =
                        self.s.client.get(&url).await?;
                    for sensor in sensors.members {
                        if sensor.odata_id.contains("FAN") {
                            url = sensor
                                .odata_id
                                .replace(&format!("/{REDFISH_ENDPOINT}/"), "");
                            let (_status_code, fan): (StatusCode, Fan) =
                                self.s.client.get(&url).await?;
                            fans.push(fan);
                        }
                    }
                }
            }
            let thermals = Thermal {
                temperatures,
                fans,
                leak_detectors: Some(leak_detectors),
                ..Default::default()
            };
            Ok(thermals)
        })
    }

    fn get_gpu_sensors<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<Vec<GPUSensors>, RedfishError>> {
        Box::pin(async move {
            Err(RedfishError::NotSupported(
                "GB200 has no sensors under Chassis/HGX_GPU_#/Sensors/".to_string(),
            ))
        })
    }

    fn get_system_event_log<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<Vec<LogEntry>, RedfishError>> {
        Box::pin(async move { self.get_system_event_log().await })
    }

    fn machine_setup<'a>(
        &'a self,
        _boot_interface: Option<crate::BootInterfaceRef<'a>>,
        _bios_profiles: &'a HashMap<
            RedfishVendor,
            HashMap<String, HashMap<BiosProfileType, HashMap<String, serde_json::Value>>>,
        >,
        _selected_profile: BiosProfileType,
        _oem_manager_profiles: &'a HashMap<
            RedfishVendor,
            HashMap<String, HashMap<BiosProfileType, HashMap<String, serde_json::Value>>>,
        >,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            self.disable_secure_boot().await?;

            let bios_attrs = self.machine_setup_attrs().await?;
            let mut attrs = HashMap::new();
            attrs.extend(bios_attrs);
            let body = HashMap::from([("Attributes", attrs)]);
            let url = format!("Systems/{}/Bios/Settings", self.s.system_id());
            self.s
                .client
                .patch(&url, body)
                .await
                .map(|_status_code| None)
        })
    }

    fn set_enable_onboard_nics<'a>(
        &'a self,
        enable_onboard_nics: EnabledDisabled,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let power_state = self.get_power_state().await?;
            if power_state != crate::PowerState::On {
                return Err(RedfishError::GenericError {
                    error: format!(
                        "set_enable_onboard_nics requires host power On, got {}",
                        power_state
                    ),
                });
            }

            // Always write: the stored value can disagree with the actual NIC
            // state after an AUX cycle. The caller owns toggle sequencing.
            self.s
                .client
                .patch(
                    "Chassis/SMM_0",
                    serde_json::json!({
                        "Oem": {"Nvidia": {"HostManagementNetworkAccess": enable_onboard_nics.is_enabled()}}
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn are_onboard_nics_enabled<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<Option<EnabledDisabled>, RedfishError>> {
        Box::pin(async move {
            let url = "Chassis/SMM_0";
            let (_, body): (_, HashMap<String, serde_json::Value>) = self.s.client.get(url).await?;
            let oem = jsonmap::get_object(&body, "Oem", url)?;
            let nvidia = jsonmap::get_object(oem, "Nvidia", url)?;
            if !nvidia.contains_key("HostManagementNetworkAccess") {
                return Ok(None);
            }
            Ok(Some(
                if jsonmap::get_bool(nvidia, "HostManagementNetworkAccess", url)? {
                    EnabledDisabled::Enabled
                } else {
                    EnabledDisabled::Disabled
                },
            ))
        })
    }

    fn machine_setup_status<'a>(
        &'a self,
        boot_interface: Option<crate::BootInterfaceRef<'a>>,
    ) -> crate::RedfishFuture<'a, Result<MachineSetupStatus, RedfishError>> {
        Box::pin(async move {
            // Resolve `InterfaceId` to a MAC via the Redfish-standard
            // EthernetInterface resource.
            let resolved_mac = match boot_interface {
                Some(b) => Some(crate::resolve_boot_interface_mac(self, b).await?),
                None => None,
            };
            let boot_interface_mac = resolved_mac.as_deref();

            // Check BIOS and BMC attributes
            let mut diffs = self.diff_bios_bmc_attr().await?;

            // Check the first boot option
            if let Some(mac) = boot_interface_mac {
                let (expected, actual) =
                    self.get_expected_and_actual_first_boot_option(mac).await?;
                if expected.is_none() || expected != actual {
                    diffs.push(MachineSetupDiff {
                        key: "boot_first".to_string(),
                        expected: expected.unwrap_or_else(|| "Not found".to_string()),
                        actual: actual.unwrap_or_else(|| "Not found".to_string()),
                    });
                }
            }

            let actual = self.are_onboard_nics_enabled().await?;
            if actual != Some(EnabledDisabled::Disabled) {
                diffs.push(MachineSetupDiff {
                    key: "HostManagementNetworkAccess".to_string(),
                    expected: EnabledDisabled::Disabled.to_string(),
                    actual: actual.map_or_else(|| "None".to_string(), |actual| actual.to_string()),
                });
            }

            // We don't lockdown on Vera Rubin, so we don't need to check for it

            Ok(MachineSetupStatus {
                is_done: diffs.is_empty(),
                diffs,
            })
        })
    }

    fn set_machine_password_policy<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            use serde_json::Value::Number;
            // These are also the defaults
            let body = HashMap::from([
                /* we were able to set AccountLockoutThreshold on the initial 3 GB200 trays we received
                   however, with the recent trays we received, it is not happy with setting a value of 0
                   for AccountLockoutThreshold: "The property 'AccountLockoutThreshold' with the requested value
                   of '0' could not be written because the value does not meet the constraints of the implementation."
                   Never lock
                  ("AccountLockoutThreshold", Number(0.into())),

                  instead, use the same threshold that we picked for vikings: the bmc will lock the account out after 4 attempts
                */
                ("AccountLockoutThreshold", Number(4.into())),
                // 600 is the smallest value it will accept. 10 minutes, in seconds.
                ("AccountLockoutDuration", Number(600.into())),
            ]);
            self.s
                .client
                .patch("AccountService", body)
                .await
                .map(|_status_code| ())
        })
    }

    fn lockdown<'a>(
        &'a self,
        _target: crate::EnabledDisabled,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            // OpenBMC does not provide a lockdown
            Ok(())
        })
    }

    fn boot_once<'a>(
        &'a self,
        target: crate::Boot,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let override_target = match target {
                crate::Boot::Pxe => BootSourceOverrideTarget::Pxe,
                crate::Boot::HardDisk => BootSourceOverrideTarget::Hdd,
                crate::Boot::UefiHttp => BootSourceOverrideTarget::UefiHttp,
            };
            Redfish::set_boot_override(
                self,
                BootOverride {
                    target: override_target,
                    enabled: BootSourceOverrideEnabled::Once,
                    mode: None,
                    http_boot_uri: None,
                },
            )
            .await?;
            Ok(())
        })
    }

    fn boot_first<'a>(
        &'a self,
        target: crate::Boot,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            match target {
                crate::Boot::Pxe => self.set_boot_order(BootOptionName::Pxe).await,
                crate::Boot::HardDisk => {
                    // We're looking for a UefiDevicePath like this:
                    // HD(1,GPT,A04D0F1E-E02F-4725-9434-0699B52D8FF2,0x800,0x100000)/\\EFI\\ubuntu\\shimaa64.efi
                    // The DisplayName will be something like "ubuntu".
                    let boot_array = self
                        .get_boot_options_ids_with_first(
                            BootOptionName::Hdd,
                            BootOptionMatchField::UefiDevicePath,
                            None,
                        )
                        .await?;
                    self.change_boot_order(boot_array).await
                }
                crate::Boot::UefiHttp => self.set_boot_order(BootOptionName::Http).await,
            }
        })
    }

    fn set_boot_override<'a>(
        &'a self,
        settings: BootOverride,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let mut boot_data: HashMap<String, serde_json::Value> = HashMap::new();
            boot_data.insert(
                "BootSourceOverrideTarget".to_string(),
                settings.target.to_string().into(),
            );
            boot_data.insert(
                "BootSourceOverrideEnabled".to_string(),
                settings.enabled.to_string().into(),
            );
            if let Some(mode) = settings.mode {
                boot_data.insert(
                    "BootSourceOverrideMode".to_string(),
                    mode.to_string().into(),
                );
            }
            if let Some(uri) = settings.http_boot_uri {
                boot_data.insert("HttpBootUri".to_string(), uri.into());
            }
            let url = format!("Systems/{}/Settings", self.s.system_id());
            self.s
                .client
                .patch(&url, HashMap::from([("Boot", boot_data)]))
                .await?;
            Ok(None)
        })
    }

    fn update_firmware_multipart<'a>(
        &'a self,
        filename: &'a Path,
        _reboot: bool,
        timeout: Duration,
        component_type: ComponentType,
    ) -> crate::RedfishFuture<'a, Result<String, RedfishError>> {
        Box::pin(async move {
            let firmware = File::open(&filename)
                .await
                .map_err(|e| RedfishError::FileError(format!("Could not open file: {}", e)))?;

            let update_service = self.s.get_update_service().await?;

            if update_service.multipart_http_push_uri.is_empty() {
                return Err(RedfishError::NotSupported(
                    "Host BMC does not support HTTP multipart push".to_string(),
                ));
            }

            let parameters = serde_json::to_string(&UpdateParameters::new(component_type))
                .map_err(|e| RedfishError::JsonSerializeError {
                    url: "".to_string(),
                    object_debug: "".to_string(),
                    source: e,
                })?;

            let (_status_code, _loc, body) = self
                .s
                .client
                .req_update_firmware_multipart(
                    filename,
                    firmware,
                    parameters,
                    &update_service.multipart_http_push_uri,
                    true,
                    timeout,
                )
                .await?;

            let task: Task =
                serde_json::from_str(&body).map_err(|e| RedfishError::JsonDeserializeError {
                    url: update_service.multipart_http_push_uri,
                    body,
                    source: e,
                })?;

            Ok(task.id)
        })
    }

    fn get_system_ethernet_interfaces<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move { Ok(vec![]) })
    }

    fn get_system_ethernet_interface<'a>(
        &'a self,
        id: &'a str,
    ) -> crate::RedfishFuture<'a, Result<crate::EthernetInterface, RedfishError>> {
        Box::pin(async move {
            Err(RedfishError::NotSupported(format!(
                "Vera Rubin doesn't have Systems EthernetInterface {id}"
            )))
        })
    }

    fn get_ports<'a>(
        &'a self,
        chassis_id: &'a str,
        network_adapter: &'a str,
    ) -> crate::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move {
            let url = format!(
                "Chassis/{}/NetworkAdapters/{}/Ports",
                chassis_id, network_adapter
            );
            self.s.get_members(&url).await
        })
    }

    fn get_port<'a>(
        &'a self,
        chassis_id: &'a str,
        network_adapter: &'a str,
        id: &'a str,
    ) -> crate::RedfishFuture<'a, Result<crate::NetworkPort, RedfishError>> {
        Box::pin(async move {
            let url = format!(
                "Chassis/{}/NetworkAdapters/{}/Ports/{}",
                chassis_id, network_adapter, id
            );
            let (_status_code, body) = self.s.client.get(&url).await?;
            Ok(body)
        })
    }

    fn get_network_device_function<'a>(
        &'a self,
        _chassis_id: &'a str,
        _id: &'a str,
        _port: Option<&'a str>,
    ) -> crate::RedfishFuture<'a, Result<NetworkDeviceFunction, RedfishError>> {
        Box::pin(async move {
            Err(RedfishError::NotSupported(
                "GB200 doesn't have Device Functions in NetworkAdapters yet".to_string(),
            ))
        })
    }

    /// http://redfish.dmtf.org/schemas/v1/NetworkDeviceFunctionCollection.json
    fn get_network_device_functions<'a>(
        &'a self,
        _chassis_id: &'a str,
    ) -> crate::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move {
            Err(RedfishError::NotSupported(
                "GB200 doesn't have Device Functions in NetworkAdapters yet".to_string(),
            ))
        })
    }

    // Set current_uefi_password to "" if there isn't one yet. By default there isn't a password.
    /// Set new_uefi_password to "" to disable it.
    fn change_uefi_password<'a>(
        &'a self,
        current_uefi_password: &'a str,
        new_uefi_password: &'a str,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let password_name = if self.s.vendor == Some(RedfishVendor::IngrasysVeraRubin) {
                INGRASYS_UEFI_PASSWORD_NAME
            } else {
                UEFI_PASSWORD_NAME
            };
            self.s
                .change_bios_password(password_name, current_uefi_password, new_uefi_password)
                .await
        })
    }

    fn change_boot_order<'a>(
        &'a self,
        boot_array: Vec<String>,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let body = HashMap::from([("Boot", HashMap::from([("BootOrder", boot_array)]))]);
            let url = format!("Systems/{}/Settings", self.s.system_id());
            self.s.client.patch(&url, body).await?;
            Ok(())
        })
    }

    fn set_boot_order_dpu_first<'a>(
        &'a self,
        boot_interface: crate::BootInterfaceRef<'a>,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let address = crate::resolve_boot_interface_mac(self, boot_interface).await?;
            let system = self.s.get_system().await?;
            let boot_options = self.boot_options(&system).await?;
            let target = dpu_http_boot_option(&boot_options, &address).ok_or_else(|| {
                RedfishError::GenericError {
                    error: format!("Could not find the UEFI HTTP IPv4 boot option for {address}"),
                }
            })?;
            let mut boot_order = system.boot.boot_order;
            promote_boot_order_entry_first(&mut boot_order, &target.boot_option_reference)?;
            self.change_boot_order(boot_order).await?;
            Ok(None)
        })
    }

    fn clear_uefi_password<'a>(
        &'a self,
        current_uefi_password: &'a str,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move { self.change_uefi_password(current_uefi_password, "").await })
    }

    fn enable_infinite_boot<'a>(&'a self) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let attrs: HashMap<String, serde_json::Value> =
                HashMap::from([("EmbeddedUefiShell".to_string(), "Disabled".into())]);
            let body = HashMap::from([("Attributes", attrs)]);
            let url = format!("Systems/{}/Bios/Settings", self.s.system_id());
            self.s.client.patch(&url, body).await.map(|_status_code| ())
        })
    }

    fn is_infinite_boot_enabled<'a>(
        &'a self,
    ) -> crate::RedfishFuture<'a, Result<Option<bool>, RedfishError>> {
        Box::pin(async move {
            let embedded_uefi_shell = self.get_embedded_uefi_shell_status().await?;
            // Infinite boot is enabled when EmbeddedUefiShell is disabled
            Ok(Some(embedded_uefi_shell == EnabledDisabled::Disabled))
        })
    }

    fn is_boot_order_setup<'a>(
        &'a self,
        boot_interface: crate::BootInterfaceRef<'a>,
    ) -> crate::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move {
            let mac = crate::resolve_boot_interface_mac(self, boot_interface).await?;
            let (expected, actual) = self.get_expected_and_actual_first_boot_option(&mac).await?;
            Ok(expected.is_some() && expected == actual)
        })
    }

    fn is_bios_setup<'a>(
        &'a self,
        _boot_interface: Option<crate::BootInterfaceRef<'a>>,
    ) -> crate::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move {
            let diffs = self.diff_bios_bmc_attr().await?;
            Ok(diffs.is_empty())
        })
    }

    fn get_firmware_for_component<'a>(
        &'a self,
        component_integrity_id: &'a str,
    ) -> crate::RedfishFuture<
        'a,
        Result<crate::model::software_inventory::SoftwareInventory, RedfishError>,
    > {
        Box::pin(async move {
            let mut id = None;

            for value in get_component_integrity_id_to_firmware_inventory_id_options()? {
                if let Some(capture) = value.pattern.captures(component_integrity_id) {
                    id = Some(format!(
                        "{}{}",
                        value.id_prefix,
                        capture
                            .get(1)
                            .ok_or_else(|| RedfishError::GenericError {
                                error: format!(
                                    "Empty capture for {}, id_prefix: {}",
                                    component_integrity_id, value.id_prefix
                                )
                            })?
                            .as_str()
                    ));
                    break;
                }
            }

            let Some(id) = id else {
                return Err(RedfishError::NotSupported(format!(
                    "No component match for {}",
                    component_integrity_id
                )));
            };
            self.get_firmware(&id).await
        })
    }

    // Get the EastWestControlEnabled attribute for the CX NIC with the given index
    fn get_spx_nic_east_west_control_enabled<'a>(
        &'a self,
        nic_index: u8,
    ) -> crate::RedfishFuture<'a, Result<Option<bool>, RedfishError>> {
        Box::pin(async move {
            if nic_index >= VR_ASTRA_NIC_COUNT {
                return Err(RedfishError::GenericError {
                    error: format!(
                        "nic_index {nic_index} out of range; expected 0..{VR_ASTRA_NIC_COUNT}"
                    ),
                });
            }
            let url = format!("Chassis/CX_{nic_index}/NetworkAdapters/CX_NIC_{nic_index}/Settings");
            let (_status_code, body): (StatusCode, HashMap<String, serde_json::Value>) =
                self.s.client.get(&url).await?;
            let oem = jsonmap::get_object(&body, "Oem", &url)?;
            let nvidia = jsonmap::get_object(oem, "Nvidia", &url)?;
            Ok(Some(jsonmap::get_bool(
                nvidia,
                "EastWestControlEnabled",
                &url,
            )?))
        })
    }

    // Set the EastWestControlEnabled attribute to the given value for the CX NIC with the given index
    fn set_spx_nic_east_west_control_enabled<'a>(
        &'a self,
        nic_index: u8,
        enabled: bool,
    ) -> crate::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            if nic_index >= VR_ASTRA_NIC_COUNT {
                return Err(RedfishError::GenericError {
                    error: format!(
                        "nic_index {nic_index} out of range; expected 0..{VR_ASTRA_NIC_COUNT}"
                    ),
                });
            }
            let body = serde_json::json!({
                "Oem": {
                    "Nvidia": {
                        "EastWestControlEnabled": enabled
                    }
                }
            });
            let url = format!("Chassis/CX_{nic_index}/NetworkAdapters/NIC_0/Settings");
            self.s.client.patch(&url, &body).await?;
            Ok(())
        })
    }

    // Get the MAC address for the CX NIC with the given index
    fn get_spx_nic_mac_address<'a>(
        &'a self,
        nic_index: u8,
    ) -> crate::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        // Given the nic index, we have to translate it into cage and MPO numbers.
        // Then the Redfish path for getting the MAC is /redfish/v1/Systems/System_0/EthernetInterfaces/NIC_0_C<cage>_<mpo>
        Box::pin(async move {
            if nic_index >= VR_ASTRA_NIC_COUNT {
                return Err(RedfishError::GenericError {
                    error: format!(
                        "nic_index {nic_index} out of range; expected 0..{VR_ASTRA_NIC_COUNT}"
                    ),
                });
            }
            let cage = Self::astra_get_cage_index(nic_index)?;
            let mpo = Self::astra_get_mpo_index(nic_index);
            let url = format!(
                "Systems/{}/EthernetInterfaces/NIC_0_C{cage}_{mpo}",
                self.s.system_id()
            );
            let (_status_code, iface): (StatusCode, crate::EthernetInterface) =
                self.s.client.get(&url).await?;
            let mac = iface.mac_address.ok_or_else(|| RedfishError::MissingKey {
                key: "MACAddress".to_string(),
                url: url.clone(),
            })?;
            Ok(Some(mac))
        })
    }

    // Get the model and name for the CX NIC with the given index
    fn get_spx_nic_model_and_name<'a>(
        &'a self,
        nic_index: u8,
    ) -> crate::RedfishFuture<'a, Result<Option<crate::SpxNicModelAndName>, RedfishError>> {
        Box::pin(async move {
            if nic_index >= VR_ASTRA_NIC_COUNT {
                return Err(RedfishError::GenericError {
                    error: format!(
                        "nic_index {nic_index} out of range; expected 0..{VR_ASTRA_NIC_COUNT}"
                    ),
                });
            }
            let chassis_id = format!("CX_{nic_index}");
            let chassis = self.get_chassis(&chassis_id).await?;
            let model = chassis.model.ok_or_else(|| RedfishError::MissingKey {
                key: "Model".to_string(),
                url: format!("Chassis/{chassis_id}"),
            })?;
            let name = chassis.name.ok_or_else(|| RedfishError::MissingKey {
                key: "Name".to_string(),
                url: format!("Chassis/{chassis_id}"),
            })?;
            Ok(Some(crate::SpxNicModelAndName { model, name }))
        })
    }
}

impl Bmc {
    /// Return the cage index for a NIC index in Astra.
    ///
    /// This is the table for CX9 label to MPO label mapping.
    ///      CX9 label   MPO label
    ///      CX-0        C1-1
    ///      CX-1        C1-2
    ///      CX-2        C3-1
    ///      CX-3        C3-2
    ///      CX-4        C7-1
    ///      CX-5        C7-2
    ///      CX-6        C5-1
    ///      CX-7        C5-2
    pub fn astra_get_cage_index(nic_index: u8) -> Result<u8, RedfishError> {
        match nic_index / 2 {
            0 => Ok(1),
            1 => Ok(3),
            2 => Ok(7),
            3 => Ok(5),
            _ => Err(RedfishError::GenericError {
                error: format!(
                    "nic_index {nic_index} out of range; expected 0..{VR_ASTRA_NIC_COUNT}"
                ),
            }),
        }
    }

    /// Return the MPO index for a NIC index in Astra.
    ///
    /// MPO index is `(nic_index % 2) + 1`.
    pub fn astra_get_mpo_index(nic_index: u8) -> u8 {
        (nic_index % 2) + 1
    }

    /// Check BIOS and BMC attributes and return differences
    async fn diff_bios_bmc_attr(&self) -> Result<Vec<MachineSetupDiff>, RedfishError> {
        let mut diffs = vec![];

        // Check BIOS and BMC attributes
        let sb = self.get_secure_boot().await?;
        if sb.secure_boot_enable.unwrap_or(false) {
            diffs.push(MachineSetupDiff {
                key: "SecureBoot".to_string(),
                expected: "false".to_string(),
                actual: "true".to_string(),
            });
        }

        let bios = self.s.bios_attributes().await?;
        let expected_attrs = self.machine_setup_attrs().await?;
        for (key, expected) in expected_attrs {
            let Some(actual) = bios.get(&key) else {
                diffs.push(MachineSetupDiff {
                    key: key.to_string(),
                    expected: expected.to_string(),
                    actual: "_missing_".to_string(),
                });
                continue;
            };
            // expected and actual are serde_json::Value which are not comparable, so to_string
            let act = actual.to_string();
            let exp = expected.to_string();
            if act != exp {
                diffs.push(MachineSetupDiff {
                    key: key.to_string(),
                    expected: exp,
                    actual: act,
                });
            }
        }

        Ok(diffs)
    }

    async fn get_expected_and_actual_first_boot_option(
        &self,
        boot_interface_mac: &str,
    ) -> Result<(Option<String>, Option<String>), RedfishError> {
        let system = self.s.get_system().await?;
        let boot_options = self.boot_options(&system).await?;
        // Resolved by reference: AMI firmware serves `Boot0003` at
        // `BootOptions/0003`, so the reference is not a resource id.
        let listed = system
            .boot
            .boot_order
            .iter()
            .map(|entry| {
                let reference = boot_order_entry_reference(entry);
                boot_options
                    .iter()
                    .find(|option| option.boot_option_reference == reference)
                    .ok_or_else(|| RedfishError::GenericError {
                        error: format!("BootOrder lists {entry}, which is not a boot option"),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let actual_first_boot_option = listed.first().map(|option| option.display_name.clone());
        let expected_first_boot_option =
            dpu_http_boot_option(listed.iter().copied(), boot_interface_mac)
                .map(|option| option.display_name.clone());

        Ok((expected_first_boot_option, actual_first_boot_option))
    }

    /// The system's boot options, from its `BootOptions` collection.
    async fn boot_options(
        &self,
        system: &crate::model::ComputerSystem,
    ) -> Result<Vec<BootOption>, RedfishError> {
        let boot_options_id =
            system
                .boot
                .boot_options
                .clone()
                .ok_or_else(|| RedfishError::MissingKey {
                    key: "boot.boot_options".to_string(),
                    url: system.odata.odata_id.clone(),
                })?;
        Ok(self
            .get_collection(boot_options_id)
            .await
            .and_then(|collection| collection.try_get::<BootOption>())?
            .members)
    }

    // name: The name of the device you want to make the first boot choice.
    async fn set_boot_order(&self, name: BootOptionName) -> Result<(), RedfishError> {
        let boot_array = self
            .get_boot_options_ids_with_first(name, BootOptionMatchField::DisplayName, None)
            .await?;
        self.change_boot_order(boot_array).await
    }

    // This function searches all reported boot options to find the
    // desired option, then prepends it to the existing boot order.
    async fn get_boot_options_ids_with_first(
        &self,
        with_name: BootOptionName,
        match_field: BootOptionMatchField,
        with_name_str: Option<&str>,
    ) -> Result<Vec<String>, RedfishError> {
        let name_str = with_name_str.unwrap_or(with_name.to_string());
        let system = self.s.get_system().await?;
        let all_boot_options = self.boot_options(&system).await?;

        // Search through all boot options to find the one we want
        let found_boot_option = all_boot_options.iter().find(|b| match match_field {
            BootOptionMatchField::DisplayName => b.display_name.starts_with(name_str),
            BootOptionMatchField::UefiDevicePath => {
                matches!(&b.uefi_device_path, Some(x) if x.starts_with(name_str))
            }
        });

        let Some(target) = found_boot_option else {
            let all_names: Vec<_> = all_boot_options
                .iter()
                .map(|b| format!("{}: {}", b.id, b.display_name))
                .collect();
            return Err(RedfishError::GenericError {
                error: format!(
                    "Could not find boot option matching {name_str} on {}; all boot options: {:#?}",
                    match_field, all_names
                ),
            });
        };

        let mut boot_order = system.boot.boot_order;
        promote_boot_order_entry_first(&mut boot_order, &target.boot_option_reference)?;
        Ok(boot_order)
    }

    async fn get_system_event_log(&self) -> Result<Vec<LogEntry>, RedfishError> {
        let url = format!("Systems/{}/LogServices/SEL/Entries", self.s.system_id());
        let (_status_code, log_entry_collection): (_, LogEntryCollection) =
            self.s.client.get(&url).await?;
        let log_entries = log_entry_collection.members;
        Ok(log_entries)
    }

    async fn machine_setup_attrs(&self) -> Result<Vec<(String, serde_json::Value)>, RedfishError> {
        let bios = self.s.bios_attributes().await?;
        let mut attrs: Vec<(String, serde_json::Value)> =
            if self.s.vendor == Some(RedfishVendor::IngrasysVeraRubin) {
                let mut attrs: Vec<(String, serde_json::Value)> = vec![
                    ("EmbeddedUefiShell".into(), "Disabled".into()),
                    ("GpuExposeAsPcie".into(), "Enabled".into()),
                ];
                if bios.get(INGRASYS_TPM_ATTR).is_some() {
                    attrs.push((INGRASYS_TPM_ATTR.into(), "Enabled".into()));
                }
                attrs
            } else {
                vec![
                    ("TPM".into(), "Enabled".into()),
                    ("EmbeddedUefiShell".into(), "Disabled".into()),
                    ("GpuExposeAsPcie".into(), true.into()),
                ]
            };

        // we need to remove dpus from the OpRomDisabledDevices list so that host can see the DPU (and the associated boot options)
        const OP_ROM_DISABLED_DEVICES_ATTR: &str = "OpRomDisabledDevices";

        if let Some(current) = bios
            .get(OP_ROM_DISABLED_DEVICES_ATTR)
            .and_then(|v| v.as_str())
        {
            let desired = op_rom_disabled_devices_without_dpus(current);
            attrs.push((OP_ROM_DISABLED_DEVICES_ATTR.into(), desired.into()));
        }

        Ok(attrs)
    }

    // get_embedded_uefi_shell_status returns the current status of the EmbeddedUefiShell BIOS attribute.
    async fn get_embedded_uefi_shell_status(&self) -> Result<EnabledDisabled, RedfishError> {
        let url = format!("Systems/{}/Bios", self.s.system_id());
        let bios_value = self.s.bios_attributes().await?;
        let bios_attributes =
            bios_value
                .as_object()
                .ok_or_else(|| RedfishError::InvalidKeyType {
                    key: "Attributes".to_string(),
                    expected_type: "object".to_string(),
                    url: url.clone(),
                })?;

        let embedded_uefi_shell = jsonmap::get_str(bios_attributes, "EmbeddedUefiShell", &url)?;

        match embedded_uefi_shell {
            "Enabled" => Ok(EnabledDisabled::Enabled),
            "Disabled" => Ok(EnabledDisabled::Disabled),
            _ => Err(RedfishError::InvalidValue {
                url,
                field: "EmbeddedUefiShell".to_string(),
                err: crate::model::InvalidValueError(format!(
                    "Expected 'Enabled' or 'Disabled', got '{}'",
                    embedded_uefi_shell
                )),
            }),
        }
    }
}

// UpdateParameters is what is sent for a multipart firmware upload's metadata.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct UpdateParameters {
    #[serde(skip_serializing_if = "Option::is_none")]
    targets: Option<Vec<String>>,
    force_update: bool,
}

impl UpdateParameters {
    pub fn new(component: ComponentType) -> UpdateParameters {
        let targets = match component {
            ComponentType::Unknown => None,
            ComponentType::BMC => Some(vec![]),
            ComponentType::EROTBMC => Some(vec!["/redfish/v1/Chassis/HGX_ERoT_BMC_0".to_string()]),
            ComponentType::EROTBIOS => Some(vec![
                "/redfish/v1/UpdateService/FirmwareInventory/EROT_BIOS_0".to_string(),
            ]),
            ComponentType::HGXBMC | ComponentType::UEFI => {
                Some(vec!["/redfish/v1/Chassis/HGX_Chassis_0".to_string()])
            }
            _ => Some(vec!["unreachable".to_string()]),
        };

        UpdateParameters {
            targets,
            force_update: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpu_http_boot_display_name_requires_exact_match() {
        let boot_option_name = "UEFI HTTPv4 (MAC:F4204D494ECC)";
        assert!(dpu_http_boot_display_name_matches(
            "UEFI HTTPv4 (MAC:F4204D494ECC)",
            boot_option_name,
        ));
        assert!(!dpu_http_boot_display_name_matches(
            "UEFI HTTPv4 (MAC:F4204D494ECC) 2",
            boot_option_name,
        ));
    }

    #[test]
    fn boot_order_entry_reference_strips_display_name_suffix() {
        assert_eq!(boot_order_entry_reference("Boot0019: Ubuntu"), "Boot0019");
        assert_eq!(boot_order_entry_reference("Boot0010"), "Boot0010");
    }

    #[test]
    fn promote_boot_order_entry_first_preserves_exact_firmware_entry() {
        let mut boot_order = vec![
            "Boot0019: Ubuntu".to_string(),
            "Boot0010: UEFI HTTPv4 (MAC:AA)".to_string(),
        ];

        promote_boot_order_entry_first(&mut boot_order, "Boot0010").unwrap();

        assert_eq!(boot_order[0], "Boot0010: UEFI HTTPv4 (MAC:AA)");
        assert_eq!(boot_order[1], "Boot0019: Ubuntu");
    }

    #[test]
    fn promote_boot_order_entry_first_works_with_bare_references() {
        let mut boot_order = vec!["Boot0019".to_string(), "Boot0010".to_string()];

        promote_boot_order_entry_first(&mut boot_order, "Boot0010").unwrap();

        assert_eq!(boot_order[0], "Boot0010");
        assert_eq!(boot_order[1], "Boot0019");
    }

    #[test]
    fn promote_boot_order_entry_first_errors_when_reference_missing() {
        let mut boot_order = vec!["Boot0019: Ubuntu".to_string()];

        let err = promote_boot_order_entry_first(&mut boot_order, "Boot0010").unwrap_err();
        assert!(matches!(err, RedfishError::GenericError { .. }));
    }

    #[test]
    fn op_rom_disabled_devices_removes_dpu_keeps_connectx() {
        assert_eq!(
            op_rom_disabled_devices_without_dpus("0x15B31023 0x15B31025 0x15B3A2DF"),
            "0x15B31023 0x15B31025",
        );
    }

    #[test]
    fn op_rom_disabled_devices_removes_every_bluefield_family() {
        assert_eq!(
            op_rom_disabled_devices_without_dpus(
                "0x15B3A2DF 0x15B3A2D9 0x15B3A2DC 0x15B3A2D2 0x15B3A2D6 0x15B31023"
            ),
            "0x15B31023",
        );
    }

    #[test]
    fn op_rom_device_is_dpu_matches_case_insensitively_and_vendor_scoped() {
        assert!(op_rom_device_is_dpu("0X15b3a2df"));
        // ConnectX device under the Mellanox vendor is not a DPU.
        assert!(!op_rom_device_is_dpu("0x15B31023"));
        // Same device id under a different vendor is not a DPU.
        assert!(!op_rom_device_is_dpu("0x8086A2DF"));
    }

    #[test]
    fn test_update_parameters_targets_all_variants() {
        let cases: Vec<(ComponentType, Option<Vec<String>>)> = vec![
            (ComponentType::Unknown, None),
            (ComponentType::BMC, Some(vec![])),
            (
                ComponentType::EROTBMC,
                Some(vec!["/redfish/v1/Chassis/HGX_ERoT_BMC_0".to_string()]),
            ),
            (
                ComponentType::EROTBIOS,
                Some(vec![
                    "/redfish/v1/UpdateService/FirmwareInventory/EROT_BIOS_0".to_string(),
                ]),
            ),
            (
                ComponentType::HGXBMC,
                Some(vec!["/redfish/v1/Chassis/HGX_Chassis_0".to_string()]),
            ),
            (
                ComponentType::UEFI,
                Some(vec!["/redfish/v1/Chassis/HGX_Chassis_0".to_string()]),
            ),
            (
                ComponentType::CPLDMID,
                Some(vec!["unreachable".to_string()]),
            ),
            (ComponentType::CPLDMB, Some(vec!["unreachable".to_string()])),
            (
                ComponentType::CPLDPDB,
                Some(vec!["unreachable".to_string()]),
            ),
            (
                ComponentType::PSU { num: 1 },
                Some(vec!["unreachable".to_string()]),
            ),
            (
                ComponentType::PCIeSwitch { num: 2 },
                Some(vec!["unreachable".to_string()]),
            ),
            (
                ComponentType::PCIeRetimer { num: 3 },
                Some(vec!["unreachable".to_string()]),
            ),
        ];

        for (component, expected_targets) in cases {
            let params = UpdateParameters::new(component.clone());
            assert_eq!(
                params.targets, expected_targets,
                "Failed for component: {:?}",
                component
            );
            assert!(
                params.force_update,
                "Force update not true for: {:?}",
                component
            );
        }
    }
}
