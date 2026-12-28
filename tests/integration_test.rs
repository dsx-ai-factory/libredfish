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
 */
/// Exercise Redfish against captured BMC resources. The mock merges ordinary PATCH
/// requests in memory and can return canned vendor responses. It does not validate
/// firmware settings or simulate applying pending BIOS changes on reboot.
///
/// See tests/mockup/README for details.
use std::{
    collections::{HashMap, HashSet},
    env,
    path::PathBuf,
    process::{Child, Command},
    sync::Once,
    thread::sleep,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context};
use libredfish::model::{certificate::Certificate, service_root::RedfishVendor};
use libredfish::model::{ComputerSystem, ODataId};
use libredfish::{
    model::{
        resource::{IsResource, ResourceCollection},
        Manager,
    },
    BiosProfileType, Chassis, EthernetInterface, NetworkAdapter, PCIeDevice, Redfish,
};
use tracing::debug;

const ROOT_DIR: &str = env!("CARGO_MANIFEST_DIR");
const PYTHON_VENV_DIR: &str = "libredfish-python-venv";

// Ports we hope are not in use
const GENERIC_PORT: &str = "8732";
const TASK_CANCELLATION_PORT: &str = "8746";
const TASK_TRANSITIONED_JOB_PORT: &str = "8748";
const DELL_PORT: &str = "8733";
const HPE_PORT: &str = "8734";
const LENOVO_PORT: &str = "8735";
const NVIDIA_DPU_PORT: &str = "8736";
const NVIDIA_DPU_BF4_PORT: &str = "8747";
const NVIDIA_VIKING_PORT: &str = "8737";
const SUPERMICRO_PORT: &str = "8738";
const DELL_MULTI_DPU_PORT: &str = "8739";
const NVIDIA_GH200_PORT: &str = "8740";
const NVIDIA_GB200_PORT: &str = "8741";
const NVIDIA_VERA_RUBIN_PORT: &str = "8745";
const NVIDIA_GBSWITCH_PORT: &str = "8742";
const LITEON_POWERSHELF_PORT: &str = "8743";
const DELTA_POWERSHELF_PORT: &str = "8744";
const LENOVO_SLOW_PENDING_PATCH_PORT: &str = "8748";

static SETUP: Once = Once::new();

macro_rules! test_vendor_collection_count {
    ($redfish:expr, $vendor_dir:expr, $method:ident, [$(($vendor:literal, $expected_count:literal)),+ $(,)?]) => {
        {
            $(
                if $vendor_dir == $vendor {
                    let collection = $redfish.$method().await?;
                    assert_eq!(collection.len(), $expected_count,
                        "Expected {} items for vendor {} using {}, got {}",
                        $expected_count, $vendor, stringify!($method), collection.len());
                }
            )+
            Ok::<(), anyhow::Error>(())
        }
    };
}

#[tokio::test]
async fn test_dell() -> Result<(), anyhow::Error> {
    run_integration_test("dell", DELL_PORT).await
}

#[tokio::test]
async fn test_dell_multi_dpu() -> Result<(), anyhow::Error> {
    run_integration_test("dell_multi_dpu", DELL_MULTI_DPU_PORT).await
}

#[tokio::test]
async fn test_hpe() -> Result<(), anyhow::Error> {
    run_integration_test("hpe", HPE_PORT).await?;
    // Keep the mock's recorded-header and request-journal contracts in the
    // normal Cargo suite, using the Python environment prepared above.
    let output = Command::new(env::temp_dir().join(PYTHON_VENV_DIR).join("bin/python"))
        .arg("-B")
        .arg(PathBuf::from(ROOT_DIR).join("tests/redfish_mock_contract_test.py"))
        .output()?;
    assert!(
        output.status.success(),
        "mock contract tests failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[tokio::test]
async fn test_lenovo() -> Result<(), anyhow::Error> {
    run_integration_test("lenovo", LENOVO_PORT).await
}

/// Skips PATCH when already first.
#[tokio::test]
async fn test_lenovo_boot_first_skips_pending_order_that_already_matches() -> anyhow::Result<()> {
    let _server = run_mockup_server_with_args("lenovo", LENOVO_SLOW_PENDING_PATCH_PORT, &["-T"])?;
    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    let redfish = pool
        .create_client(libredfish::Endpoint {
            host: "127.0.0.1".to_string(),
            port: Some(LENOVO_SLOW_PENDING_PATCH_PORT.parse()?),
            ..Default::default()
        })
        .await?;
    redfish.boot_first(libredfish::Boot::Pxe).await?;
    let err = redfish
        .boot_first(libredfish::Boot::HardDisk)
        .await
        .expect_err("a changed boot order must still be sent");
    assert!(
        matches!(&err, libredfish::RedfishError::NetworkError { url, source }
            if url.ends_with("/Systems/1/Pending") && source.is_timeout()),
        "unexpected error: {err}"
    );
    Ok(())
}

#[tokio::test]
async fn test_nvidia_dpu() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_dpu", NVIDIA_DPU_PORT).await
}

#[tokio::test]
async fn test_nvidia_dpu_bf4_restart() -> anyhow::Result<()> {
    // Models BF4-26.10-0007: `Systems/BlueField_0` has no `ComputerSystem.Reset`
    // and `Chassis/BlueField_0` does not advertise `NvidiaChassis.Reset`. The mock
    // accepts that OEM action only with the body {"ResetType": "ArmReset"}, and
    // deliberately fails every POST to the standard `Chassis.Reset` so the test
    // pins the OEM path: 26.10-0007 advertises `PowerCycle` there, which a DPU
    // restart must never send.
    let _server = run_mockup_server("nvidia_dpu_bf4", NVIDIA_DPU_BF4_PORT)?;
    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    let redfish = pool
        .create_client(libredfish::Endpoint {
            host: "127.0.0.1".to_string(),
            port: Some(NVIDIA_DPU_BF4_PORT.parse()?),
            ..Default::default()
        })
        .await?;
    redfish
        .power(libredfish::SystemPowerControl::ForceRestart)
        .await?;
    Ok(())
}

#[tokio::test]
async fn test_nvidia_viking() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_viking", NVIDIA_VIKING_PORT).await
}

#[tokio::test]
async fn test_supermicro() -> Result<(), anyhow::Error> {
    run_integration_test("supermicro", SUPERMICRO_PORT).await
}

#[tokio::test]
async fn test_nvidia_gb200() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_gb200", NVIDIA_GB200_PORT).await
}

#[tokio::test]
#[ignore = "VR redfish not available"]
async fn test_nvidia_vera_rubin() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_vera_rubin", NVIDIA_VERA_RUBIN_PORT).await
}

#[tokio::test]
async fn test_nvidia_gbswitch() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_gbswitch", NVIDIA_GBSWITCH_PORT).await
}

#[tokio::test]
async fn test_nvidia_gh200() -> Result<(), anyhow::Error> {
    run_integration_test("nvidia_gh200", NVIDIA_GH200_PORT).await
}

#[tokio::test]
async fn test_task_cancellation() -> anyhow::Result<()> {
    // Use the real HTTP client against the existing TLS mock server. Only DELETE
    // has canned responses at these task paths, so this also checks the method.
    let _server = run_mockup_server("task_cancellation", TASK_CANCELLATION_PORT)?;
    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    let client = pool.create_standard_client(libredfish::Endpoint {
        host: "127.0.0.1".to_string(),
        port: Some(TASK_CANCELLATION_PORT.parse()?),
        ..Default::default()
    })?;
    for (task_id, expected) in [
        ("completed", Ok(true)),
        ("pending", Ok(false)),
        ("task ?#%2e%2e-é", Ok(false)),
        ("missing", Ok(true)),
        ("unsupported", Err("unsupported")),
        ("failed", Err("http_503")),
    ] {
        let result = client
            .cancel_task(task_id)
            .await
            .map_err(|error| match error {
                libredfish::RedfishError::NotSupported(_) => "unsupported",
                libredfish::RedfishError::HTTPErrorCode { status_code, .. }
                    if status_code == 503 =>
                {
                    "http_503"
                }
                error => panic!("unexpected cancellation failure for {task_id}: {error}"),
            });
        assert_eq!(result, expected, "task {task_id}");
    }
    for task_id in [
        "",
        ".",
        "..",
        "../Managers/1",
        "../../ComponentIntegrity/1",
        "/redfish/v1/TaskService/Tasks/completed",
        "completed/child",
        "completed/",
        r"..\Managers\1",
        "\t..",
        "completed\n",
        "completed\0",
    ] {
        assert!(
            matches!(
                client.cancel_task(task_id).await,
                Err(libredfish::RedfishError::InvalidValue { .. })
            ),
            "expected invalid task identifier: {task_id:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_task_transitioned_to_job() -> anyhow::Result<()> {
    let _server = run_mockup_server("task_transitioned_job", TASK_TRANSITIONED_JOB_PORT)?;
    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    let client = pool.create_standard_client(libredfish::Endpoint {
        host: "127.0.0.1".to_string(),
        port: Some(TASK_TRANSITIONED_JOB_PORT.parse()?),
        ..Default::default()
    })?;
    for (task_id, expected_id, expected_state, expected_percent) in [
        ("xcc2", "JobR000001-Update", "Running", 40),
        ("xcc3", "FW_Update_2", "Running", 90),
        ("no_job", "no_job", "Completed", 100),
    ] {
        let task = client.get_task(task_id).await?;
        assert_eq!(task.id, expected_id, "task {task_id}");
        assert_eq!(
            task.task_state.map(|state| state.to_string()).as_deref(),
            Some(expected_state),
            "task {task_id}"
        );
        assert_eq!(
            task.percent_complete,
            Some(expected_percent),
            "task {task_id}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_forbidden_error_handling() -> anyhow::Result<()> {
    let _mockup_server = run_mockup_server("forbidden", GENERIC_PORT); // stops on drop

    let endpoint = libredfish::Endpoint {
        host: format!("127.0.0.1:{GENERIC_PORT}"),
        ..Default::default()
    };

    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    let redfish = pool.create_standard_client(endpoint)?;

    match redfish.get_chassis_all().await {
        Ok(_) => panic!("Request should have failed with password change required"),
        Err(libredfish::RedfishError::PasswordChangeRequired { .. }) => {} // what we want
        Err(err) => panic!("Unexpected error response: {}", err),
    }

    match redfish.get_systems().await {
        Ok(_) => panic!("Request should have failed with an HTTP error code"),
        Err(libredfish::RedfishError::HTTPErrorCode { status_code, .. }) => {
            assert_eq!(status_code, 403, "Response status code should be forbidden");
        }
        Err(err) => panic!("Unexpected error response: {}", err),
    }

    Ok(())
}

#[tokio::test]
async fn test_liteon_powershelf() -> Result<(), anyhow::Error> {
    run_integration_test("liteon_powershelf", LITEON_POWERSHELF_PORT).await
}

#[tokio::test]
async fn test_delta_powershelf() -> Result<(), anyhow::Error> {
    run_integration_test("delta_powershelf", DELTA_POWERSHELF_PORT).await
}

async fn nvidia_dpu_integration_test(redfish: &dyn Redfish) -> Result<(), anyhow::Error> {
    let vendor = redfish.get_service_root().await?.vendor;
    assert!(vendor.is_some() && vendor.unwrap() == "Nvidia");
    let sw_inventories = redfish.get_software_inventories().await?;
    assert!(redfish
        .get_firmware(&sw_inventories[0])
        .await?
        .version
        .is_some());
    let boot = redfish.get_system().await?.boot;
    let mut boot_array = boot.boot_order;
    assert!(boot_array.len() > 1);
    boot_array.swap(0, 1);
    redfish.change_boot_order(boot_array).await?;

    let system = redfish.get_system().await?;
    assert_ne!(system.serial_number, None);

    let manager_eth_interfaces = redfish.get_manager_ethernet_interfaces().await?;
    assert!(!manager_eth_interfaces.is_empty());
    assert!(redfish
        .get_manager_ethernet_interface(&manager_eth_interfaces[0])
        .await?
        .mac_address
        .is_some());

    let chassis = redfish.get_chassis_all().await?;
    assert!(!chassis.is_empty());
    assert!(redfish.get_chassis(&chassis[0]).await?.name.is_some());

    let network_adapters = redfish.get_chassis_network_adapters(&chassis[0]).await?;
    let ports = redfish.get_ports(&chassis[0], &network_adapters[0]).await?;
    assert!(!ports.is_empty());
    assert!(redfish
        .get_port(&chassis[0], &network_adapters[0], &ports[0])
        .await?
        .current_speed_gbps
        .is_some());

    let netdev_funcs = redfish.get_network_device_functions(&chassis[0]).await?;
    assert!(!netdev_funcs.is_empty());
    assert!(redfish
        .get_network_device_function(&chassis[0], &netdev_funcs[0], None)
        .await?
        .ethernet
        .and_then(|ethernet| ethernet.mac_address)
        .is_some());

    assert_ne!(chassis.iter().find(|&x| *x == "Card1"), None);
    let chassis = redfish.get_chassis("Card1").await?;
    assert_ne!(chassis.serial_number, None);

    assert_eq!(
        chassis.serial_number.as_ref().unwrap().trim(),
        system.serial_number.as_ref().unwrap().trim()
    );

    let certificates = redfish.get_secure_boot_certificates("db").await?;
    assert!(!certificates.is_empty());
    let certificate: Certificate = redfish.get_secure_boot_certificate("db", "1").await?;
    assert!(certificate
        .issuer
        .get("CommonName")
        .is_some_and(|x| x.as_str().unwrap().contains("NVIDIA BlueField")));

    redfish.reset_bios().await?;

    Ok(())
}

fn run_mockup_server(vendor_dir: &'static str, port: &'static str) -> anyhow::Result<MockupServer> {
    run_mockup_server_with_args(vendor_dir, port, &[])
}

/// Starts mockup server with flags.
fn run_mockup_server_with_args(
    vendor_dir: &'static str,
    port: &'static str,
    extra_args: &'static [&'static str],
) -> anyhow::Result<MockupServer> {
    SETUP.call_once(move || {
        use tracing_subscriber::fmt::Layer;
        use tracing_subscriber::prelude::*;
        use tracing_subscriber::{filter::LevelFilter, EnvFilter};
        tracing_subscriber::registry()
            .with(
                EnvFilter::builder()
                    .with_default_directive(LevelFilter::INFO.into())
                    .from_env_lossy()
                    .add_directive("hyper=warn".parse().unwrap())
                    .add_directive("reqwest=warn".parse().unwrap())
                    .add_directive("rustls=warn".parse().unwrap()),
            )
            .with(
                Layer::default()
                    .compact()
                    .with_file(true)
                    .with_line_number(true)
                    .with_ansi(false),
            )
            .init();
        match create_python_venv() {
            Ok(pip) => {
                if let Err(e) = install_python_requirements(pip) {
                    tracing::info!("failed to install python requirements {e}")
                };
            }
            Err(e) => {
                tracing::info!("failed to create python venv {e}")
            }
        }
    });
    test_python_venv()?;
    let python = env::temp_dir()
        .join(PYTHON_VENV_DIR)
        .join("bin")
        .join("python");
    let mut mockup_server = MockupServer {
        vendor_dir,
        port,
        extra_args,
        python,
        process: None,
    };
    mockup_server.start()?; // stops on drop
    Ok(mockup_server)
}

/// Capture the library's diagnostics only while the Redfish call is polled.
async fn capture_network_debug<T>(call: impl std::future::Future<Output = T>) -> (T, String) {
    use std::sync::Mutex;
    use tracing::instrument::WithSubscriber;

    let logs = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_env_filter("libredfish::network=debug")
            .with_ansi(false)
            .with_writer(Mutex::new(Vec::<u8>::new()))
            .finish(),
    );
    let result = call.with_subscriber(logs.clone()).await;
    let bytes = logs
        .downcast_ref::<Mutex<Vec<u8>>>()
        .unwrap()
        .lock()
        .unwrap();
    (result, String::from_utf8(bytes.clone()).unwrap())
}

/// A checked BIOS write takes values from the caller. It returns iLO's reply
/// even when the status, headers and body tell different stories.
async fn verify_hpe_checked_bios_write(redfish: &dyn Redfish) -> anyhow::Result<()> {
    use libredfish::FirmwarePatchBodyError::{InvalidJson, Unreadable};
    use serde_json::{json, Value};

    const SETTINGS: &str = "Systems/1/Bios/settings/";
    const TARGET: &str = "/redfish/v1/Systems/1/Bios/settings/";
    let client = &redfish.std_redfish().client;
    let (_, original) = client.get::<Value>(SETTINGS).await?;
    // Start with an empty attribute map so an extra preset value cannot hide
    // amongst the captured settings.
    client.patch(SETTINGS, json!({"Attributes":null})).await?;
    let attributes = HashMap::from([("Dhcpv4".to_string(), json!("Disabled"))]);
    let reply = redfish.set_bios_checked(attributes.clone()).await?;
    assert_eq!(reply.target, TARGET);
    assert_eq!(reply.status, reqwest::StatusCode::NO_CONTENT);
    assert!(matches!(reply.body, Ok(None)));
    assert_eq!(
        client.get::<Value>(SETTINGS).await?.1["Attributes"],
        json!(attributes)
    );

    let refusal =
        json!({"error":{"code":"Base.1.0.GeneralError","message":"private-firmware-text"}});
    let other_task = json!({
        "@odata.id":"/redfish/v1/TaskService/Tasks/42",
        "Payload":{"HttpOperation":"POST","TargetUri":"/redfish/v1/Systems/other"}
    });
    let tasks = [
        "/redfish/v1/TaskService/Tasks/42",
        "/redfish/v1/TaskService/Tasks/41",
        "/redfish/v1/TaskService/Tasks/42",
    ];
    let reads = || client.get::<Vec<String>>("Systems/1?mockGetRequests=true");
    let before_reads = reads().await?.1;
    let other_attributes =
        HashMap::from([("AnotherAttribute".to_string(), json!("private-input"))]);
    for (status, body, locations, body_error) in [
        (200, &refusal, &[][..], None),
        (202, &other_task, &tasks[..], None),
        (202, &other_task, &tasks[..1], Some(Unreadable)),
        (502, &refusal, &[][..], Some(InvalidJson)),
        // A different reachable resource would accept a redirected PATCH.
        (307, &refusal, &["/redfish/v1/Systems/1"][..], None),
    ] {
        let mut response = json!({"status":status,"body":body,"locations":locations});
        match body_error {
            Some(InvalidJson) => response["rawBody"] = json!("private-firmware-text"),
            Some(Unreadable) => response["truncateBody"] = json!(true),
            None => {}
        }
        client
            .patch(SETTINGS, json!({"@mock.patchResponse":response}))
            .await?;
        let requests =
            || client.get::<Vec<Vec<String>>>("Systems/1/Bios/settings?mockPatchRequests=true");
        let before = requests().await?.1.len();
        let (result, trace) =
            capture_network_debug(redfish.set_bios_checked(other_attributes.clone())).await;
        let reply = result?;
        assert_eq!(reply.status.as_u16(), status);
        let received = reply
            .locations
            .iter()
            .map(|v| v.to_str())
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(received, locations);
        assert!(trace.contains(&format!("RX {status}")));
        assert!(!trace.contains("private-firmware-text"));
        assert!(!trace.contains("private-input"));
        assert!(!trace.contains("TaskService/Tasks"));
        assert!(!format!("{reply:?}").contains("private-firmware-text"));
        if let Some(expected) = body_error {
            assert_eq!(reply.body, Err(expected));
        } else {
            assert_eq!(
                reply.body.as_ref().expect("complete reply").as_ref(),
                Some(body)
            );
        }
        assert_eq!(requests().await?.1.len(), before + 1);
    }
    assert_eq!(
        reads().await?.1,
        before_reads,
        "a checked write must not poll or rediscover"
    );
    assert_eq!(
        client.get::<Value>(SETTINGS).await?.1["Attributes"],
        json!(attributes)
    );
    client
        .patch(SETTINGS, json!({"Attributes":original["Attributes"]}))
        .await?;
    Ok(())
}

/// The caller chooses every reference, including the head. A stale snapshot
/// must not overwrite an independent edit, and a lost reply must not cause a replay.
async fn verify_hpe_checked_boot_order(redfish: &dyn Redfish) -> anyhow::Result<()> {
    use reqwest::header::HeaderValue;
    use serde_json::{json, Value};

    let client = &redfish.std_redfish().client;
    let (_, original) = client.get::<Value>("Systems/1").await?;
    let serve = |reply: Value| client.patch("Systems/1", json!({"@mock.getResponse":reply}));
    // A trailing-slash alias serves a valid System too. Its revision must not
    // be mistaken for the revision of the original PATCH target.
    serve(
        json!({"status":307,"headers":{"Location":"/redfish/v1/Systems/1/"},
        "body":r#"{"Boot":{"BootOrder":[]}}"#}),
    )
    .await?;
    assert!(matches!(
        redfish.get_boot_order_snapshot().await,
        Err(libredfish::FirmwareReadError(
            libredfish::RedfishError::HTTPErrorCode {
                status_code: reqwest::StatusCode::TEMPORARY_REDIRECT,
                ..
            }
        ))
    ));

    // An unreported order cannot verify an empty replacement. When an empty
    // array is reported, the header revision protects it even with a bad body tag.
    serve(json!({"body":r#"{"Boot":{}}"#})).await?;
    assert!(matches!(
        redfish.get_boot_order_snapshot().await,
        Err(libredfish::FirmwareReadError(
            libredfish::RedfishError::JsonDeserializeError { .. }
        ))
    ));
    serve(json!({"headers":{"ETag":"W/\"empty\""},
        "body":r#"{"Boot":{"BootOrder":[]},"@odata.etag":false}"#}))
    .await?;
    let empty = redfish.get_boot_order_snapshot().await?;
    assert!(empty.order.is_empty());
    assert_eq!(empty.etag, Some(HeaderValue::from_static("W/\"empty\"")));

    client.patch("Systems/1", json!({
        "Boot":{"BootOrder":["network","disk"]}, "@odata.etag":"\"old\"",
        "@mock.afterGet":{"Boot":{"BootOrder":["network","usb","disk"]}, "@odata.etag":"\"new\""}
    })).await?;
    let snapshot = redfish.get_boot_order_snapshot().await?;
    assert_eq!(snapshot.order, ["network", "disk"]);
    assert_eq!(snapshot.etag, Some(HeaderValue::from_static("\"old\"")));
    let before_stale = hpe_patch_requests(redfish).await?.len();
    let rejected = redfish
        .set_boot_order_checked(snapshot.order, snapshot.etag)
        .await?;
    assert_eq!(rejected.status, reqwest::StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before_stale..],
        &[vec!["\"old\"".to_string()]]
    );
    let current = redfish.get_boot_order_snapshot().await?;
    assert_eq!(current.order, ["network", "usb", "disk"]);
    let mut order = current.order;
    order.reverse();
    let before = hpe_patch_requests(redfish).await?.len();
    let invalid = redfish
        .set_boot_order_checked(order.clone(), Some(HeaderValue::from_static("*")))
        .await;
    assert!(matches!(
        invalid,
        Err(libredfish::FirmwareWriteError::NotSent(
            libredfish::RedfishError::InvalidValue { field, .. }
        )) if field == "If-Match"
    ));
    assert_eq!(hpe_patch_requests(redfish).await?.len(), before);
    let reply = redfish
        .set_boot_order_checked(order.clone(), current.etag)
        .await?;
    assert_eq!(reply.status, reqwest::StatusCode::NO_CONTENT);
    assert_eq!(reply.target, "/redfish/v1/Systems/1");
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"new\"".to_string()]]
    );
    assert_eq!(redfish.get_boot_order_snapshot().await?.order, order);

    client
        .patch(
            "Systems/1",
            json!({"@mock.patchResponse":{"disconnectAfterApply":true}}),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    order.swap(1, 2);
    let result = redfish.set_boot_order_checked(order.clone(), None).await;
    assert!(matches!(
        result,
        Err(libredfish::FirmwareWriteError::Attempted(_))
    ));
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[Vec::<String>::new()]
    );
    assert_eq!(redfish.get_boot_order_snapshot().await?.order, order);

    client.patch("Systems/1", json!({
        "Boot":{"BootOrder":original["Boot"]["BootOrder"]}, "@odata.etag":original["@odata.etag"]
    })).await?;
    Ok(())
}

/// Verify HPE's pending and active BIOS boundaries and the exact persistent
/// HTTP target; a mock PATCH response alone proves neither.
async fn verify_hpe_http_boot(redfish: &dyn libredfish::Redfish) -> anyhow::Result<()> {
    // Read back the mock system's selected reference independently of
    // the library's own status check.
    assert!(redfish.supports_ipv6_http_boot_order());
    let nic = libredfish::BootInterfaceRef::Mac("b8:3f:d2:d7:f7:4a".parse()?);
    // Seed the pending BIOS with the opposite policy. Reading it back avoids
    // mistaking the mock's factory defaults for a successful setup write.
    let client = &redfish.std_redfish().client;
    let settings = "Systems/1/Bios/settings/";
    let oem_order = "Systems/1/Bios/oem/hpe/boot/settings/";
    let (_, oem_before): (_, serde_json::Value) = client.get(oem_order).await?;
    client
        .patch(
            settings,
            serde_json::json!({"Attributes":{
                "PrebootNetworkEnvPolicy":"IPv4", "Ipv6ConfigPolicy":"Manual",
                "Dhcpv4":"Disabled", "HttpSupport":"Disabled"
            }}),
        )
        .await?;
    let profiles = HashMap::new();
    redfish
        .machine_setup_for_http_boot(
            Some(nic),
            &profiles,
            BiosProfileType::Performance,
            &profiles,
            libredfish::HttpBootFamily::Ipv6,
        )
        .await?;
    let (_, staged): (_, serde_json::Value) = client.get(settings).await?;
    assert_eq!(staged["Attributes"]["PrebootNetworkEnvPolicy"], "Auto");
    assert_eq!(staged["Attributes"]["Ipv6ConfigPolicy"], "Automatic");
    assert_eq!(staged["Attributes"]["Dhcpv4"], "Enabled");
    assert_eq!(staged["Attributes"]["HttpSupport"], "Auto");
    let (_, oem_after): (_, serde_json::Value) = client.get(oem_order).await?;
    assert_eq!(
        oem_after["PersistentBootConfigOrder"],
        oem_before["PersistentBootConfigOrder"]
    );

    // Pending settings are already correct. Until both active BIOS keys
    // converge, a post-reboot poll must not advance provisioning.
    for (environment, assignment, http, ready) in [
        ("IPv4", "Automatic", "Auto", false),
        ("Auto", "Manual", "Auto", false),
        // A reported but disabled HTTP setting is still not ready.
        ("Auto", "Automatic", "Disabled", false),
        ("Auto", "Automatic", "Auto", true),
    ] {
        client
            .patch(
                "Systems/1/Bios/",
                serde_json::json!({"Attributes": {
                    "PrebootNetworkEnvPolicy": environment, "Ipv6ConfigPolicy": assignment,
                    "HttpSupport": http
                }}),
            )
            .await?;
        assert_eq!(
            redfish
                .is_bios_setup_for_http_boot(Some(nic), libredfish::HttpBootFamily::Ipv6)
                .await?,
            ready,
            "{environment}/{assignment}/{http}"
        );
    }
    // An absent active HttpSupport must report drift, not prevent the IPv6
    // setup caller from reaching repair. Keep the legacy IPv4 parse error.
    let (_, mut active): (_, serde_json::Value) = client.get("Systems/1/Bios/").await?;
    active["Attributes"]
        .as_object_mut()
        .expect("BIOS attributes")
        .remove("HttpSupport");
    // PATCH merges objects in the fixture; clear the map before replacing it
    // so HttpSupport is genuinely absent rather than inherited from defaults.
    client
        .patch("Systems/1/Bios/", serde_json::json!({"Attributes": null}))
        .await?;
    client
        .patch(
            "Systems/1/Bios/",
            serde_json::json!({"Attributes": active["Attributes"]}),
        )
        .await?;
    let (_, served): (_, serde_json::Value) = client.get("Systems/1/Bios/").await?;
    assert_eq!(served["Attributes"], active["Attributes"]);
    let status = redfish.is_bios_setup(Some(nic)).await;
    assert!(
        matches!(&status,
        Err(libredfish::RedfishError::MissingKey { key, .. }) if key == "HttpSupport"),
        "{status:?}"
    );
    assert!(
        !redfish
            .is_bios_setup_for_http_boot(Some(nic), libredfish::HttpBootFamily::Ipv6)
            .await?
    );

    // Staging a repair does not make active BIOS ready until firmware applies it.
    client
        .patch(
            settings,
            serde_json::json!({"Attributes": {"HttpSupport": "Disabled"}}),
        )
        .await?;
    redfish
        .machine_setup_for_http_boot(
            Some(nic),
            &profiles,
            BiosProfileType::Performance,
            &profiles,
            libredfish::HttpBootFamily::Ipv6,
        )
        .await?;
    let (_, staged): (_, serde_json::Value) = client.get(settings).await?;
    assert_eq!(staged["Attributes"]["HttpSupport"], "Auto");
    let (_, served): (_, serde_json::Value) = client.get("Systems/1/Bios/").await?;
    assert_eq!(served["Attributes"], active["Attributes"]);
    assert!(
        !redfish
            .is_bios_setup_for_http_boot(Some(nic), libredfish::HttpBootFamily::Ipv6)
            .await?
    );
    // A null Dhcpv4 must still fail while HttpSupport is absent; an early
    // not-ready result for HttpSupport must not hide the other parse error.
    client
        .patch(
            "Systems/1/Bios/",
            serde_json::json!({"Attributes": {"Dhcpv4": null}}),
        )
        .await?;
    let status = redfish
        .is_bios_setup_for_http_boot(Some(nic), libredfish::HttpBootFamily::Ipv6)
        .await;
    assert!(
        matches!(&status,
        Err(libredfish::RedfishError::MissingKey { key, .. }) if key == "Dhcpv4"),
        "{status:?}"
    );
    // Restore Dhcpv4 and simulate firmware applying the pending HTTP setting.
    client
        .patch(
            "Systems/1/Bios/",
            serde_json::json!({"Attributes": {"Dhcpv4": "Enabled", "HttpSupport": "Auto"}}),
        )
        .await?;
    assert!(
        redfish
            .is_bios_setup_for_http_boot(Some(nic), libredfish::HttpBootFamily::Ipv6)
            .await?
    );

    redfish.set_boot_order_dpu_first(nic).await?;
    let ipv4_order = redfish.get_system().await?.boot.boot_order;
    assert_eq!(ipv4_order.first().map(String::as_str), Some("Boot002B"));
    assert!(redfish.is_boot_order_setup(nic).await?);
    // Both public status paths must see the disk that moved ahead of IPv4
    // during discovery before reporting that the host can boot from this NIC.
    let moved = serde_json::json!({
        "Boot": {"BootOrder": ["Boot002B", "Boot0013"]},
        "@mock.afterGet": {"Boot": {"BootOrder": ["Boot0013"]}}
    });
    client.patch("Systems/1", moved.clone()).await?;
    assert!(!redfish.is_boot_order_setup(nic).await?);

    client.patch("Systems/1", moved).await?;
    let status = redfish.machine_setup_status(Some(nic)).await?;
    assert!(status.diffs.iter().any(|diff| diff.key == "boot_first"
        && diff.actual == "Boot0013"
        && diff.expected.contains("order changed during discovery")));
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder":ipv4_order}}),
        )
        .await?;
    // This legacy aggregate checks IPv4, independently of the other BIOS diffs.
    let status = redfish.machine_setup_status(Some(nic)).await?;
    assert!(!status.diffs.iter().any(|diff| diff.key == "boot_first"));
    assert!(
        !redfish
            .is_http_boot_first(nic, libredfish::HttpBootFamily::Ipv6)
            .await?
    );

    verify_hpe_conditional_boot_writes(redfish, nic).await?;
    redfish
        .set_http_boot_first(nic, libredfish::HttpBootFamily::Ipv6)
        .await?;
    let ipv6_order = redfish.get_system().await?.boot.boot_order;
    assert_eq!(ipv6_order.first().map(String::as_str), Some("Boot002C"));
    let status = redfish.machine_setup_status(Some(nic)).await?;
    let diff = status
        .diffs
        .iter()
        .find(|diff| diff.key == "boot_first")
        .expect("IPv4 boot-order difference");
    assert_eq!(
        (diff.expected.as_str(), diff.actual.as_str()),
        ("Boot002B", "Boot002C")
    );
    assert!(
        redfish
            .is_http_boot_first(nic, libredfish::HttpBootFamily::Ipv6)
            .await?
    );
    assert!(!redfish.is_boot_order_setup(nic).await?);

    // A missing NIC must not select another port's IPv6 HTTP option.
    let absent = libredfish::BootInterfaceRef::Mac("02:00:00:00:00:01".parse()?);
    assert!(matches!(
        redfish
            .set_http_boot_first(absent, libredfish::HttpBootFamily::Ipv6)
            .await,
        Err(libredfish::RedfishError::MissingBootOption(_))
    ));
    assert_eq!(redfish.get_system().await?.boot.boot_order, ipv6_order);
    assert!(
        !redfish
            .is_http_boot_first(absent, libredfish::HttpBootFamily::Ipv6)
            .await?
    );

    // The OCP port's label omits its MAC; iLO identifies the HTTP entry by its path.
    let ocp = libredfish::BootInterfaceRef::InterfaceId("1");
    let v6 = libredfish::HttpBootFamily::Ipv6;
    // Keep the captured, typed OCP path as a control for the read and write.
    redfish.set_http_boot_first(ocp, v6).await?;
    assert!(redfish.is_http_boot_first(ocp, v6).await?);
    // The setter and status share a lookup; check the HTTP reference itself.
    let typed_order = redfish.get_system().await?.boot.boot_order;
    assert_eq!(typed_order.first().map(String::as_str), Some("Boot0025"));
    // Drop only the interface type from captured BootOptions/27. Read it
    // back so a no-op fixture PATCH cannot pass using the original spelling.
    let resource = "Systems/1/BootOptions/27";
    let path = "PciRoot(0x1)/Pci(0x1,0x3)/Pci(0x0,0x0)/MAC(507C6F11F2A6)/IPv6(0000:0000:0000:0000:0000:0000:0000:0000)/Uri()";
    client
        .patch(resource, serde_json::json!({"UefiDevicePath": path}))
        .await?;
    let (_, served): (_, serde_json::Value) = client.get(resource).await?;
    assert_eq!(served["UefiDevicePath"], path);
    // Only promotion of the marked order triggers the mock's POST response.
    let busy = ["post-test-marker", "Boot0025"];
    client
        .patch("Systems/1", serde_json::json!({"Boot":{"BootOrder":busy}}))
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    assert!(matches!(
        redfish.set_http_boot_first(ocp, v6).await,
        Err(libredfish::RedfishError::BootOrderWriteDuringPost)
    ));
    assert_eq!(redfish.get_system().await?.boot.boot_order, busy);
    let expected_tag = redfish
        .get_system()
        .await?
        .odata
        .odata_etag
        .expect("POST fixture has a revision");
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec![expected_tag]]
    );
    assert!(!redfish.is_http_boot_first(ocp, v6).await?);
    // The legacy IPv4 API still reports this refusal as success.
    let busy_v4 = ["post-test-marker", "Boot002B"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder":busy_v4}}),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    assert!(redfish.set_boot_order_dpu_first(nic).await?.is_none());
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[Vec::<String>::new()]
    );
    assert_eq!(redfish.get_system().await?.boot.boot_order, busy_v4);
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder":ipv6_order}}),
        )
        .await?;
    // Both instances target the same OCP port. This reference is eligible for
    // promotion even though it is not first in the restored order.
    let composite = format!("{path},{path}");
    client
        .patch(resource, serde_json::json!({"UefiDevicePath": composite}))
        .await?;
    // The old single path also qualifies, so prove which fixture the setter will see.
    let (_, served): (_, serde_json::Value) = client.get(resource).await?;
    assert_eq!(served["UefiDevicePath"], composite);
    redfish.set_http_boot_first(ocp, v6).await?;
    assert_eq!(
        redfish
            .get_system()
            .await?
            .boot
            .boot_order
            .first()
            .map(String::as_str),
        Some("Boot0025")
    );
    assert!(redfish.is_http_boot_first(ocp, v6).await?);
    // The reference is first, but no longer identifies only the requested NIC.
    let mixed = format!("{path},MAC(020000000002)/IPv4(0.0.0.0)");
    client
        .patch(resource, serde_json::json!({"UefiDevicePath": mixed}))
        .await?;
    assert!(!redfish.is_http_boot_first(ocp, v6).await?);
    // Start the setter with a different reference first, so a mistaken write
    // would change the order we read back.
    redfish.set_boot_order_dpu_first(nic).await?;
    let mut restored = redfish.get_system().await?.boot.boot_order;
    assert_eq!(restored.first().map(String::as_str), Some("Boot002B"));
    assert!(matches!(
        redfish.set_http_boot_first(ocp, v6).await,
        Err(libredfish::RedfishError::MissingBootOption(_))
    ));
    assert_eq!(redfish.get_system().await?.boot.boot_order, restored);
    restored.sort();
    let mut original = ipv4_order;
    original.sort();
    assert_eq!(restored, original);

    // A disabled HTTP entry must not make the same port's PXE option
    // eligible, even if firmware gives that PXE path an HTTP-looking label.
    client
        .patch(
            "Systems/1/BootOptions/1",
            serde_json::json!({"BootOptionEnabled": false}),
        )
        .await?;
    client
        .patch(
            "Systems/1/BootOptions/2",
            serde_json::json!({"DisplayName": "B8:3F:D2:D7:F7:4A (HTTP(S) IPv6)"}),
        )
        .await?;
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::MissingBootOption(_))
    ));

    verify_hpe_ordered_http_options(redfish, nic).await
}

/// Observe actual attempts so an unchanged array cannot hide an unwanted PATCH.
async fn hpe_patch_requests(redfish: &dyn Redfish) -> anyhow::Result<Vec<Vec<String>>> {
    Ok(redfish
        .std_redfish()
        .client
        .get("Systems/1?mockPatchRequests=true")
        .await?
        .1)
}

/// Observe the System reads bracketing each collection scan, so a final
/// result alone cannot hide a cached collection or a premature confirmation.
async fn hpe_discovery_requests(redfish: &dyn libredfish::Redfish) -> anyhow::Result<Vec<String>> {
    let (_, requests): (_, Vec<String>) = redfish
        .std_redfish()
        .client
        .get("Systems/1?mockGetRequests=true")
        .await?;
    Ok(requests
        .into_iter()
        .filter(|path| path == "Systems/1" || path == "Systems/1/BootOptions")
        .collect())
}

/// Writes use exactly the last snapshot's revision; no-op and unusable-revision
/// paths send nothing. IPv4 remains unconditional, including after a conflict.
async fn verify_hpe_conditional_boot_writes(
    redfish: &dyn libredfish::Redfish,
    nic: libredfish::BootInterfaceRef<'_>,
) -> anyhow::Result<()> {
    let client = &redfish.std_redfish().client;
    let saved = redfish.get_system().await?;
    let v6 = libredfish::HttpBootFamily::Ipv6;
    // Disk, IPv4 HTTP and IPv6 HTTP for this NIC, respectively.
    let initial = ["Boot0013", "Boot002B", "Boot002C"];
    for (case, newer, promoted) in [
        // The same order can belong to a newer System revision; comparing
        // only BootOrder is not a substitute for the firmware precondition.
        (
            "revision only",
            initial.to_vec(),
            vec!["Boot002C", "Boot002B", "Boot0013"],
        ),
        // A concurrent writer can add a reference that the old array would lose.
        (
            "new reference",
            vec!["Boot0013", "firmware-added", "Boot002C", "Boot002B"],
            vec!["Boot002C", "firmware-added", "Boot0013", "Boot002B"],
        ),
    ] {
        client.patch("Systems/1", serde_json::json!({
            "Boot": {"BootOrder": initial}, "@odata.etag": "W/\"before\"", "@mock.etagHeader": null,
            "@mock.beforePatch": {"Boot": {"BootOrder": newer}, "@odata.etag": "W/\"after\""}
        })).await?;
        let before = hpe_patch_requests(redfish).await?.len();
        let rejected = redfish.set_http_boot_first(nic, v6).await;
        assert!(
            matches!(rejected,
            Err(libredfish::RedfishError::HTTPErrorCode { status_code, .. })
                if status_code == reqwest::StatusCode::PRECONDITION_FAILED),
            "{case}: {rejected:?}"
        );
        assert_eq!(redfish.get_system().await?.boot.boot_order, newer, "{case}");
        assert_eq!(
            &hpe_patch_requests(redfish).await?[before..],
            &[vec!["W/\"before\"".to_string()]],
            "{case}"
        );
        redfish.set_http_boot_first(nic, v6).await?;
        assert_eq!(
            redfish.get_system().await?.boot.boot_order,
            promoted,
            "{case}"
        );
    }

    // Revision-only changes trigger rediscovery; the confirmed revision must
    // then protect the replacement order.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": initial}, "@odata.etag": "\"first\"",
                "@mock.afterGet": {"@odata.etag": "\"last\""}
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"last\"".to_string()]]
    );
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot002B", "Boot0013"]
    );

    for (case, header, body) in [
        // A transport ETag takes precedence over a stale body annotation.
        ("header", Some("W/\"header\""), Some("\"body\"")),
        // A valid header does not require a body annotation.
        ("header only", Some("\"header-only\""), None),
        // Redfish also supplies the resource revision in `@odata.etag`.
        ("body", None, Some("W/\"body\"")),
    ] {
        client
            .patch(
                "Systems/1",
                serde_json::json!({
                    "Boot": {"BootOrder": initial}, "@odata.etag": body, "@mock.etagHeader": header
                }),
            )
            .await?;
        let (_, served, headers) = client
            .req::<serde_json::Value, String>(
                reqwest::Method::GET,
                "Systems/1",
                None,
                None,
                None,
                Vec::new(),
            )
            .await?;
        let served = served.expect("the System GET has a JSON body");
        assert!(served.get("@mock.etagHeader").is_none(), "{case}");
        assert_eq!(served["@odata.etag"], serde_json::json!(body), "{case}");
        assert_eq!(
            headers
                .as_ref()
                .and_then(|h| h.get(reqwest::header::ETAG))
                .map(|h| h.to_str().expect("fixture ETag is ASCII")),
            header,
            "{case}"
        );
        let before = hpe_patch_requests(redfish).await?.len();
        redfish.set_http_boot_first(nic, v6).await?;
        assert_eq!(
            &hpe_patch_requests(redfish).await?[before..],
            &[vec![header
                .or(body)
                .expect("positive case has a revision")
                .to_string()]],
            "{case}"
        );
        assert_eq!(
            redfish.get_system().await?.boot.boot_order,
            ["Boot002C", "Boot002B", "Boot0013"],
            "{case}"
        );
    }

    // HTTP permits opaque non-UTF-8 bytes. The Python peer emits this header
    // as Latin-1; verify its raw byte and the condition observed on the PATCH.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": initial}, "@odata.etag": "\"body\"",
                "@mock.etagHeader": "\"\u{ff}\""
            }),
        )
        .await?;
    let (_, _, headers) = client
        .req::<serde_json::Value, String>(
            reqwest::Method::GET,
            "Systems/1",
            None,
            None,
            None,
            Vec::new(),
        )
        .await?;
    assert_eq!(
        headers
            .as_ref()
            .and_then(|h| h.get(reqwest::header::ETAG))
            .map(reqwest::header::HeaderValue::as_bytes),
        Some(b"\"\xff\"".as_slice())
    );
    let before = hpe_patch_requests(redfish).await?.len();
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"\u{ff}\"".to_string()]]
    );
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot002B", "Boot0013"]
    );

    for (case, tag) in [
        // Without a revision, nothing protects the replacement array.
        ("missing", None),
        // '*' tests existence, not the specific revision that was read.
        ("wildcard", Some("*")),
    ] {
        client
            .patch(
                "Systems/1",
                serde_json::json!({
                    "Boot": {"BootOrder": initial}, "@odata.etag": tag, "@mock.etagHeader": null
                }),
            )
            .await?;
        let before = hpe_patch_requests(redfish).await?.len();
        assert!(
            matches!(
                redfish.set_http_boot_first(nic, v6).await,
                Err(libredfish::RedfishError::BootOrderRevisionUnavailable)
            ),
            "{case}"
        );
        assert_eq!(
            redfish.get_system().await?.boot.boot_order,
            initial,
            "{case}"
        );
        assert_eq!(hpe_patch_requests(redfish).await?.len(), before, "{case}");
    }
    // An unusable revision must not prevent the legacy IPv4 promotion.
    redfish.set_boot_order_dpu_first(nic).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002B", "Boot0013", "Boot002C"]
    );
    // Different malformed headers still mean no usable revision. They must
    // neither trigger revision churn nor fall back to the valid body tag.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": initial}, "@odata.etag": "\"body\"",
                "@mock.etagHeader": "*",
                "@mock.afterGet": {"@mock.etagHeader": "unquoted-one",
                    "@mock.afterGet": {"@mock.etagHeader": "unquoted-two"}}
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    let result = redfish.set_http_boot_first(nic, v6).await;
    assert!(
        matches!(
            result,
            Err(libredfish::RedfishError::BootOrderRevisionUnavailable)
        ),
        "{result:?}"
    );
    assert_eq!(hpe_patch_requests(redfish).await?.len(), before);
    assert_eq!(redfish.get_system().await?.boot.boot_order, initial);
    for (case, second_order, promoted, expected_reads) in [
        // IPv4 must not rescan just because the revision changed.
        (
            "revision only",
            initial,
            ["Boot002B", "Boot0013", "Boot002C"],
            ["Systems/1", "Systems/1/BootOptions", "Systems/1"].as_slice(),
        ),
        // A reorder does rescan; revision churn must not abort that retry either.
        (
            "reorder then revision",
            ["Boot002C", "Boot002B", "Boot0013"],
            ["Boot002B", "Boot002C", "Boot0013"],
            [
                "Systems/1",
                "Systems/1/BootOptions",
                "Systems/1",
                "Systems/1/BootOptions",
                "Systems/1",
            ]
            .as_slice(),
        ),
    ] {
        client
            .patch(
                "Systems/1",
                serde_json::json!({
                    "Boot": {"BootOrder": initial}, "@odata.etag": "\"v4-before\"",
                    "@mock.etagHeader": null,
                    "@mock.afterGet": {
                        "Boot": {"BootOrder": second_order}, "@odata.etag": "\"v4-read2\"",
                        "@mock.afterGet": {"@odata.etag": "\"v4-read3\""}
                    },
                    "@mock.beforePatch": {"@odata.etag": "\"v4-after\""}
                }),
            )
            .await?;
        let before = hpe_patch_requests(redfish).await?.len();
        let reads_before = hpe_discovery_requests(redfish).await?.len();
        redfish.set_boot_order_dpu_first(nic).await?;
        assert_eq!(
            &hpe_discovery_requests(redfish).await?[reads_before..],
            expected_reads,
            "{case}"
        );
        assert_eq!(
            &hpe_patch_requests(redfish).await?[before..],
            &[Vec::<String>::new()],
            "{case}"
        );
        assert_eq!(
            redfish.get_system().await?.boot.boot_order,
            promoted,
            "{case}"
        );
    }
    // An already-correct order needs no PATCH, even without a revision.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot002C", "Boot0013"]},
                "@odata.etag": null, "@mock.etagHeader": null
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    assert!(redfish.set_http_boot_first(nic, v6).await?.is_none());
    assert_eq!(hpe_patch_requests(redfish).await?.len(), before);
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot0013"]
    );
    // A separate revision read after the final order read would incorrectly
    // authorize the old array with this newer tag and lose firmware's addition.
    let newer = ["Boot0013", "firmware-added", "Boot002C"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": initial}, "@odata.etag": "\"paired\"",
                "@mock.afterGet": {"@mock.afterGet": {
                    "Boot": {"BootOrder": newer}, "@odata.etag": "\"newer\""
                }}
            }),
        )
        .await?;
    assert!(matches!(redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::HTTPErrorCode { status_code, .. })
            if status_code == reqwest::StatusCode::PRECONDITION_FAILED));
    assert_eq!(redfish.get_system().await?.boot.boot_order, newer);

    // Endpoint-wide custom headers must not supply an alternative revision to
    // the one protecting this write. Exercise the public client constructor.
    let custom = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?
        .create_client_with_vendor(
            libredfish::Endpoint {
                host: client.host().to_string(),
                ..Default::default()
            },
            RedfishVendor::Hpe,
            vec![(reqwest::header::IF_MATCH, "*".to_string())],
        )
        .await?;
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": initial}, "@odata.etag": "\"exclusive\""
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    custom.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"exclusive\"".to_string()]]
    );
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot002B", "Boot0013"]
    );

    // The same endpoint wildcard is retained only when the checked caller
    // supplies no condition; it must never accompany a specific revision.
    let snapshot = custom.get_boot_order_snapshot().await?;
    let before = hpe_patch_requests(redfish).await?.len();
    for etag in [Some(snapshot.etag.unwrap()), None] {
        let reply = custom
            .set_boot_order_checked(snapshot.order.clone(), etag)
            .await?;
        assert_eq!(reply.status, reqwest::StatusCode::NO_CONTENT);
    }
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"exclusive\"".to_string()], vec!["*".to_string()]]
    );

    for (status, body, post_refusal) in [
        // Preserve the authoritative status even when its body names POST.
        (
            412,
            serde_json::json!({"error":{"code":"iLO.2.15.UnableToModifyDuringSystemPOST"}}),
            false,
        ),
        // Prose mentioning POST is not the refusal's message identifier.
        (
            401,
            serde_json::json!({"error":{"message":"UnableToModifyDuringSystemPOST is unrelated"}}),
            false,
        ),
        // Real Redfish errors can carry the identifier only in extended info.
        (
            400,
            serde_json::json!({"error":{"code":"Base.1.GeneralError", "@Message.ExtendedInfo":[{"MessageId":"iLO.2.15.UnableToModifyDuringSystemPOST"}]}}),
            true,
        ),
    ] {
        client
            .patch(
                "Systems/1",
                serde_json::json!({
                    "Boot": {"BootOrder": initial}, "@odata.etag": "\"error\"",
                    "@mock.patchResponse": {"status": status, "body": body}
                }),
            )
            .await?;
        let error = redfish
            .set_http_boot_first(nic, v6)
            .await
            .expect_err("firmware refusal is an error");
        if post_refusal {
            assert!(matches!(
                error,
                libredfish::RedfishError::BootOrderWriteDuringPost
            ));
        } else {
            assert!(
                matches!(error, libredfish::RedfishError::HTTPErrorCode { status_code, .. } if status_code.as_u16() == status)
            );
        }
        assert_eq!(redfish.get_system().await?.boot.boot_order, initial);
    }
    // Restore the caller's order and body revision, with no synthetic header.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": saved.boot.boot_order}, "@odata.etag": saved.odata.odata_etag,
                "@mock.etagHeader": null
            }),
        )
        .await?;
    Ok(())
}

/// The collection may include duplicates and firmware can reorder them while
/// the client reads their resources. Check the actual order iLO would retain.
async fn verify_hpe_ordered_http_options(
    redfish: &dyn libredfish::Redfish,
    nic: libredfish::BootInterfaceRef<'_>,
) -> anyhow::Result<()> {
    let client = &redfish.std_redfish().client;
    let v6 = libredfish::HttpBootFamily::Ipv6;
    // Copy the captured HTTP path so both references qualify on this NIC.
    // The collection always lists Boot002C before Boot002A.
    let http_resource = "Systems/1/BootOptions/1";
    let (_, http): (_, serde_json::Value) = client.get(http_resource).await?;
    client
        .patch(
            http_resource,
            serde_json::json!({"BootOptionEnabled": true, "DisplayName": null}),
        )
        .await?;
    // Member 4 has no reference and cannot be in BootOrder. Scans that need
    // the disk at member 9 must pass it without rejecting the whole inventory.
    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({"BootOptionReference": null}),
        )
        .await?;
    // Raw callers still see a missing reference and a missing display name;
    // the firmware paths belong in the returned inventory, not in diagnostics.
    let unlisted = redfish.get_boot_option_fields("4").await?;
    assert!(unlisted.boot_option_reference.is_none());
    assert!(unlisted.boot_option_enabled.is_none());
    let (result, trace) = capture_network_debug(redfish.get_boot_option_fields("1")).await;
    let fields = result?;
    assert_eq!(fields.boot_option_enabled, Some(true));
    assert_eq!(fields.display_name, None);
    assert_eq!(
        fields.uefi_device_path.as_deref(),
        http["UefiDevicePath"].as_str()
    );
    assert!(trace.contains("RX 200"));
    for diagnostic in [trace, format!("{fields:?}")] {
        assert!(!diagnostic.contains("B83FD2D7F74A"));
        assert!(!diagnostic.contains(http_resource));
    }
    assert!(matches!(redfish.get_boot_option_fields("1/another").await,
        Err(libredfish::FirmwareReadError(libredfish::RedfishError::InvalidValue { field, .. }))
            if field == "Id"));

    // A checked read preserves the original licensing refusal for explicit
    // inspection, without printing its body or member path on failure.
    let refusal: serde_json::Value = serde_json::from_str(include_str!(
        "mockups/hpe/redfish/v1/TaskService/Tasks/unlicensed/custom.json"
    ))?;
    client
        .patch(
            http_resource,
            serde_json::json!({"@mock.getResponse":refusal}),
        )
        .await?;
    let (result, trace) = capture_network_debug(redfish.get_boot_option_fields("1")).await;
    let error = result.unwrap_err();
    assert!(trace.contains("RX 403"));
    for diagnostic in [trace, format!("{error}"), format!("{error:?}")] {
        assert!(!diagnostic.contains("LicenseKeyRequired"));
        assert!(!diagnostic.contains(http_resource));
    }
    let libredfish::RedfishError::HTTPErrorCode {
        status_code,
        response_body,
        ..
    } = error.0
    else {
        anyhow::bail!("expected the checked member's HTTP refusal");
    };
    assert_eq!(status_code, reqwest::StatusCode::FORBIDDEN);
    assert_eq!(response_body, refusal["body"].as_str().unwrap());
    client
        .patch(
            "Systems/1/BootOptions/2",
            serde_json::json!({
                "UefiDevicePath": http["UefiDevicePath"]
            }),
        )
        .await?;
    for (case, ready, before, after) in [
        // No other member accounts for Boot0021. A schema-valid null is
        // unlisted, not a decode error to propagate after exhausting inventory.
        (
            "null reference is not an unreadable member",
            false,
            vec!["Boot0021", "Boot002C"],
            vec!["Boot002C", "Boot0021"],
        ),
        // An unlisted duplicate cannot mask the eligible first reference.
        (
            "unlisted duplicate",
            true,
            vec!["Boot002A", "Boot0013"],
            vec!["Boot002A", "Boot0013"],
        ),
        // Neither the first nor the last eligible collection member always wins.
        (
            "later collection member wins",
            false,
            vec!["Boot0013", "Boot002A", "Boot002C"],
            vec!["Boot002A", "Boot0013", "Boot002C"],
        ),
        (
            "earlier collection member wins",
            false,
            vec!["Boot0013", "Boot002C", "Boot002A"],
            vec!["Boot002C", "Boot0013", "Boot002A"],
        ),
    ] {
        client
            .patch(
                "Systems/1",
                serde_json::json!({"Boot":{"BootOrder": before}}),
            )
            .await?;
        assert_eq!(redfish.is_http_boot_first(nic, v6).await?, ready, "{case}");
        let (result, trace) = capture_network_debug(redfish.set_http_boot_first(nic, v6)).await;
        assert!(result?.is_none(), "{case}");
        assert!(trace.contains("RX 200"));
        assert!(
            !trace.contains(http_resource),
            "{case}: member path in trace"
        );
        assert!(
            !trace.contains("B83FD2D7F74A"),
            "{case}: device path in trace"
        );
        assert_eq!(redfish.get_system().await?.boot.boot_order, after, "{case}");
        assert!(redfish.is_http_boot_first(nic, v6).await?, "{case}");
    }
    // The old order needs member 4, which has become unreadable. The new
    // first entry is independently provable. On the final GET, change the disk
    // order once more: an otherwise invisible redundant PATCH would erase it.
    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({"BootOptionReference": 17}),
        )
        .await?;
    let ready = ["Boot002C", "Boot0013", "Boot002A"];
    let latest = ["Boot002C", "Boot002A", "Boot0013"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot0021", "Boot002A", "Boot002C"]},
                "@mock.afterGet": {
                    "Boot": {"BootOrder": ready},
                    "@mock.afterGet": {
                        "Boot": {"BootOrder": ready},
                        "@mock.afterGet": {"Boot": {"BootOrder": latest}}
                    }
                }
            }),
        )
        .await?;
    assert!(redfish.set_http_boot_first(nic, v6).await?.is_none());
    assert_eq!(redfish.get_system().await?.boot.boot_order, latest);

    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({"BootOptionReference": null}),
        )
        .await?;
    // Model iLO disabling the first option and advancing the header revision,
    // without changing BootOrder or its body tag. A cached no-op would miss it.
    client
        .patch(
            http_resource,
            serde_json::json!({
                "BootOptionEnabled": true, "@mock.afterGet": {"BootOptionEnabled": false}
            }),
        )
        .await?;
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot002C", "Boot002A", "Boot0013"]},
                "@odata.etag": "\"eligibility-body\"", "@mock.etagHeader": "\"eligibility-before\"",
                "@mock.afterGet": {"@mock.etagHeader": "\"eligibility-after\""}
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002A", "Boot002C", "Boot0013"]
    );
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"eligibility-after\"".to_string()]]
    );

    // Continuous revision changes exhaust the same retry as order changes.
    // No write is safe until a later poll observes a stable discovery pass.
    // The first scan also has a decode error; revalidation must happen before
    // returning it. The next scan can read this disabled, nonmatching member.
    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({
                "BootOptionReference": 17,
                "@mock.afterGet": {"BootOptionReference": "Boot0021", "BootOptionEnabled": false}
            }),
        )
        .await?;
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot0021", "Boot002A"]},
                "@odata.etag": "\"revision-1\"", "@mock.etagHeader": null,
                "@mock.afterGet": {"@odata.etag": "\"revision-2\"",
                    "@mock.afterGet": {"@odata.etag": "\"revision-3\""}}
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    let reads_before = hpe_discovery_requests(redfish).await?.len();
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::BootOrderChanged)
    ));
    assert_eq!(
        &hpe_discovery_requests(redfish).await?[reads_before..],
        [
            "Systems/1",
            "Systems/1/BootOptions",
            "Systems/1",
            "Systems/1/BootOptions",
            "Systems/1"
        ]
    );
    assert_eq!(hpe_patch_requests(redfish).await?.len(), before);
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot0021", "Boot002A"]
    );
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002A", "Boot0021"]
    );

    // On a reorder, eligibility must also be read again: iLO disabled the
    // previously observed winner, leaving the other HTTP entry as the winner.
    // Keep the revision stable during the retry so this remains a success case.
    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({"BootOptionReference": null}),
        )
        .await?;
    client
        .patch(
            http_resource,
            serde_json::json!({
                "BootOptionEnabled": true, "@mock.afterGet": {"BootOptionEnabled": false}
            }),
        )
        .await?;
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot002C", "Boot002A"]},
                "@odata.etag": "\"discovery-first\"", "@mock.etagHeader": null,
                "@mock.afterGet": {
                    "Boot": {"BootOrder": ["Boot0013", "Boot002C", "Boot002A"]},
                    "@odata.etag": "\"discovery-final\""
                }
            }),
        )
        .await?;
    let before = hpe_patch_requests(redfish).await?.len();
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002A", "Boot002C", "Boot0013"]
    );
    assert_eq!(
        &hpe_patch_requests(redfish).await?[before..],
        &[vec!["\"discovery-final\"".to_string()]]
    );
    client
        .patch(
            http_resource,
            serde_json::json!({"BootOptionEnabled": true}),
        )
        .await?;
    // Two changes exhaust this call's retry. The extra disk appears after
    // the final GET and witnesses that no stale or redundant PATCH was sent.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot0013", "Boot002A", "Boot002C"]},
                "@mock.afterGet": {
                    "Boot": {"BootOrder": ["Boot0013", "Boot002C", "Boot002A"]},
                    "@mock.afterGet": {
                        "Boot": {"BootOrder": ["Boot000F", "Boot002A"]},
                        "@mock.afterGet": {"Boot": {"BootOrder": ["Boot000F", "Boot002A", "Boot0013"]}}
                    }
                }
            }),
        )
        .await?;
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::BootOrderChanged)
    ));
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot000F", "Boot002A", "Boot0013"]
    );
    // A fresh poll can promote the remaining eligible entry once iLO settles.
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002A", "Boot000F", "Boot0013"]
    );

    // An initially unlisted option can become promotable during this call.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": []},
                "@mock.afterGet": {"Boot": {"BootOrder": ["Boot0013", "Boot002C"]}}
            }),
        )
        .await?;
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot0013"]
    );

    // Expansion must neither expose the test control data nor consume the
    // update staged for the next direct GET of this System.
    client
        .patch(
            "Systems/1",
            serde_json::json!({
                "Boot": {"BootOrder": ["Boot002C"]},
                "@mock.afterGet": {"Boot": {"BootOrder": ["Boot0013"]}}
            }),
        )
        .await?;
    let (_, expanded): (_, serde_json::Value) = client.get("Systems?$expand=.($levels=1)").await?;
    let system = &expanded["Members"][0];
    assert_eq!(system["Boot"]["BootOrder"], serde_json::json!(["Boot002C"]));
    assert!(system.get("@mock.afterGet").is_none());
    assert!(system.get("@mock.etagHeader").is_none());
    assert_eq!(redfish.get_system().await?.boot.boot_order, ["Boot002C"]);
    assert_eq!(redfish.get_system().await?.boot.boot_order, ["Boot0013"]);

    // Eligible options outside BootOrder must not be inserted into it.
    let disk_only = ["Boot0013"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder": disk_only}}),
        )
        .await?;
    assert!(!redfish.is_http_boot_first(nic, v6).await?);
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::MissingBootOption(reason)) if reason.contains("in BootOrder")
    ));
    assert_eq!(redfish.get_system().await?.boot.boot_order, disk_only);

    // A disabled first option must not hide a listed, enabled one. Supply
    // the second option's identity through its label, as on pathless iLO entries.
    client
        .patch(
            http_resource,
            serde_json::json!({"BootOptionEnabled": false}),
        )
        .await?;
    client
        .patch(
            "Systems/1/BootOptions/2",
            serde_json::json!({
                "UefiDevicePath": null, "DisplayName": "B8:3F:D2:D7:F7:4A (HTTP(S) IPv6)"
            }),
        )
        .await?;
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder":["Boot002C", "Boot002A"]}}),
        )
        .await?;
    assert!(!redfish.is_http_boot_first(nic, v6).await?);
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002A", "Boot002C"]
    );
    client
        .patch(
            http_resource,
            serde_json::json!({"BootOptionEnabled": true}),
        )
        .await?;

    // An unreadable member is an error only if it could still change the answer.
    client
        .patch(
            "Systems/1/BootOptions/4",
            serde_json::json!({"BootOptionReference": 17}),
        )
        .await?;
    // One ineligible member resolves both occurrences; preserve them on write.
    // The unreadable member precedes the disk in collection order. Once the
    // real disk is read, no unresolved slot depends on that error.
    let before = ["Boot0013", "Boot0013", "Boot002C"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder": before}}),
        )
        .await?;
    assert!(!redfish.is_http_boot_first(nic, v6).await?);
    redfish.set_http_boot_first(nic, v6).await?;
    assert_eq!(
        redfish.get_system().await?.boot.boot_order,
        ["Boot002C", "Boot0013", "Boot0013"]
    );
    // The unaccounted reference might qualify: don't promote a known option past it.
    let unknown_first = ["Boot0021", "Boot002C"];
    client
        .patch(
            "Systems/1",
            serde_json::json!({"Boot":{"BootOrder": unknown_first}}),
        )
        .await?;
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::JsonDeserializeError { .. })
    ));
    assert_eq!(redfish.get_system().await?.boot.boot_order, unknown_first);
    // With no listed references, even the malformed inventory is irrelevant.
    client
        .patch("Systems/1", serde_json::json!({"Boot":{"BootOrder": []}}))
        .await?;
    assert!(!redfish.is_http_boot_first(nic, v6).await?);
    assert!(matches!(
        redfish.set_http_boot_first(nic, v6).await,
        Err(libredfish::RedfishError::MissingBootOption(_))
    ));
    Ok(())
}

async fn run_integration_test(
    vendor_dir: &'static str,
    port: &'static str,
) -> Result<(), anyhow::Error> {
    let _mockup_server = match run_mockup_server(vendor_dir, port) {
        // stops on drop
        Ok(x) => x,
        // The HPE boot contract is verified against these resources; skipping
        // the mock would report success without exercising the implementation.
        Err(e) if vendor_dir == "hpe" => return Err(e),
        Err(e) => {
            tracing::info!("Skipping integration tests, env error {e}");
            return Ok(());
        }
    };

    let endpoint = libredfish::Endpoint {
        host: format!("127.0.0.1:{port}"),
        ..Default::default()
    };

    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()?;
    // Delta power shelves advertise no vendor in the service root and expose
    // no `/Systems`, so anonymous auto-detection would fall back to the
    // standard client and fail. Force the vendor like a real (authenticated)
    // caller would via `create_client_with_vendor`.
    let redfish = if vendor_dir == "delta_powershelf" {
        pool.create_client_with_vendor(endpoint, RedfishVendor::DeltaPowerShelf, Vec::new())
            .await?
    } else {
        pool.create_client(endpoint).await?
    };

    if vendor_dir == "nvidia_dpu" {
        return nvidia_dpu_integration_test(redfish.as_ref()).await;
    }

    // Inspect the system
    let _system = redfish.get_system().await?;

    let mut all_macs = HashSet::new();
    let manager_eth_interfaces = redfish.get_manager_ethernet_interfaces().await?;
    assert!(!manager_eth_interfaces.is_empty());
    let mut manager_eth_interface_states = Vec::new();
    for iface in &manager_eth_interfaces {
        let state = redfish.get_manager_ethernet_interface(iface).await?;
        let mac = state.mac_address.clone().unwrap();
        if !all_macs.insert(mac.clone()) {
            panic!("Duplicate MAC address {} on interface {}", mac, iface);
        }
        manager_eth_interface_states.push(state);
    }

    if vendor_dir != "nvidia_gh200"
        && vendor_dir != "nvidia_gb200"
        && vendor_dir != "nvidia_vera_rubin"
        && vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        let system_eth_interfaces = redfish.get_system_ethernet_interfaces().await?;
        assert!(!system_eth_interfaces.is_empty());
        let mut system_eth_interface_states: Vec<libredfish::EthernetInterface> = Vec::new();
        for iface in &system_eth_interfaces {
            let state = redfish.get_system_ethernet_interface(iface).await?;
            let mac = state.mac_address.clone().unwrap();
            if !all_macs.insert(mac.clone()) {
                panic!("Duplicate MAC address {} on interface {}", mac, iface);
            }
            system_eth_interface_states.push(state);
        }
    }

    let chassis = redfish.get_chassis_all().await?;
    assert!(!chassis.is_empty());
    let mut tested_lenovo_adapter_ports = vendor_dir != "lenovo";
    for chassis_id in &chassis {
        let _chassis = redfish.get_chassis(chassis_id).await?;
        let Ok(chassis_net_adapters) = redfish.get_chassis_network_adapters(chassis_id).await
        else {
            continue;
        };
        for net_adapter_id in &chassis_net_adapters {
            let _value = redfish
                .get_chassis_network_adapter(chassis_id, net_adapter_id)
                .await?;
        }

        if vendor_dir == "lenovo" {
            if let Some(adapter_id) = chassis_net_adapters
                .iter()
                .find(|adapter_id| adapter_id.as_str() == "slot-27")
            {
                let ports = redfish.get_ports(chassis_id, adapter_id).await?;
                assert_eq!(ports, ["1", "2", "3", "4"]);

                let port = redfish.get_port(chassis_id, adapter_id, &ports[0]).await?;
                assert_eq!(port.mac_addresses()?, ["00:62:0b:4c:28:4e".parse()?]);
                tested_lenovo_adapter_ports = true;
            }
        }

        if vendor_dir == "hpe" {
            let adapter_ids = redfish.get_base_network_adapters(chassis_id).await?;
            assert!(!adapter_ids.is_empty());
            for adapter_id in &adapter_ids {
                redfish
                    .get_base_network_adapter(chassis_id, adapter_id)
                    .await?;
            }
        }
    }
    assert!(tested_lenovo_adapter_ports);

    if vendor_dir != "liteon_powershelf" && vendor_dir != "delta_powershelf" {
        assert_eq!(redfish.get_power_state().await?, libredfish::PowerState::On);
    }
    if vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        assert!(redfish.bios().await?.len() > 8);
    }

    if vendor_dir == "supermicro" {
        let profiles = HashMap::new();
        redfish
            .machine_setup(None, &profiles, BiosProfileType::Performance, &profiles)
            .await?;
        let status = redfish.machine_setup_status(None).await?;
        assert!(
            status
                .diffs
                .iter()
                .all(|diff| !diff.key.starts_with("Re_tryBoot")),
            "Retry Boot must not prevent Supermicro setup from converging"
        );
    }

    // Exercise vendor-specific BIOS reset dispatch. The mock server validates
    // that the target resource or action exists, but does not apply the reset.
    if matches!(
        vendor_dir,
        "dell"
            | "dell_multi_dpu"
            | "lenovo"
            | "supermicro"
            | "nvidia_viking"
            | "nvidia_gb200"
            | "nvidia_gh200"
    ) {
        redfish.reset_bios().await?;
    }

    // Delta power shelves expose no `/Systems` resource, so there is no
    // `ComputerSystem.Reset` action to drive system power control.
    if vendor_dir != "delta_powershelf" {
        redfish
            .power(libredfish::SystemPowerControl::GracefulShutdown)
            .await?;
        redfish
            .power(libredfish::SystemPowerControl::ForceOff)
            .await?;
        redfish.power(libredfish::SystemPowerControl::On).await?;
    }

    // A real BMC requires a reboot after every change, so pretend for accuracy.
    // Dell will 400 Bad Request if you make two consecutive changes.
    if vendor_dir != "liteon_powershelf" && vendor_dir != "delta_powershelf" {
        redfish
            .lockdown(libredfish::EnabledDisabled::Disabled)
            .await?;
    }
    if vendor_dir != "delta_powershelf" {
        redfish
            .power(libredfish::SystemPowerControl::ForceRestart)
            .await?;
    }

    // The Supermicro mockup advertises neither the OEM ACCycle reset nor the
    // FullPowerCycle reset type (its ResetActionInfo lists only PowerCycle).
    if vendor_dir == "supermicro" {
        assert!(matches!(
            redfish
                .power(libredfish::SystemPowerControl::ACPowercycle)
                .await,
            Err(libredfish::RedfishError::NotSupported(_))
        ));
    }
    if vendor_dir == "dell" {
        // we're testing against static files, so these don't change
        assert!(redfish.lockdown_status().await?.is_fully_disabled());
        // A BOSS controller remains discoverable when it reports no drives.
        let controller = redfish
            .get_boss_controller()
            .await?
            .expect("Dell mockup should expose its BOSS controller");
        assert_eq!(controller.id, "BOSS.SL.16-1");
        assert!(matches!(controller.drives, Some(drives) if drives.is_empty()));
    }

    if vendor_dir != "nvidia_gh200"
        && vendor_dir != "nvidia_gb200"
        && vendor_dir != "nvidia_vera_rubin"
        && vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        redfish.setup_serial_console().await?;
        redfish
            .power(libredfish::SystemPowerControl::ForceRestart)
            .await?;
        assert!(redfish.serial_console_status().await?.is_fully_enabled());
    }

    if vendor_dir != "nvidia_gh200"
        && vendor_dir != "nvidia_gb200"
        && vendor_dir != "nvidia_vera_rubin"
        && vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        redfish.clear_tpm().await?;
        // The mockup includes TPM clear pending operation
        assert!(!redfish.pending().await?.is_empty());
        if vendor_dir == "supermicro" {
            redfish.clear_pending().await?;
        }
    }
    if vendor_dir != "delta_powershelf" {
        redfish
            .power(libredfish::SystemPowerControl::ForceRestart)
            .await?;
    }

    if vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        redfish.boot_once(libredfish::Boot::Pxe).await?;
        redfish.boot_first(libredfish::Boot::HardDisk).await?;
    }

    if vendor_dir == "nvidia_gh200" {
        let target = libredfish::BootInterfaceRef::Mac(mac_address::MacAddress::new([
            0x58, 0xA2, 0xE1, 0xBB, 0xB1, 0x0F,
        ]));
        assert!(redfish.is_bios_setup(Some(target)).await?);
        assert!(!redfish.is_boot_order_setup(target).await?);
        assert!(redfish
            .machine_setup_status(Some(target))
            .await?
            .diffs
            .iter()
            .any(|diff| diff.key == "boot_first"));
        redfish.set_boot_order_dpu_first(target).await?;
    }

    if vendor_dir == "nvidia_gb200" {
        // Exercise unchanged GB200 fixture paths before changing any options.
        let legacy_target = libredfish::BootInterfaceRef::Mac(mac_address::MacAddress::new([
            0xD0, 0xF4, 0x05, 0x43, 0x95, 0x04,
        ]));
        let target = libredfish::BootInterfaceRef::Mac(mac_address::MacAddress::new([
            0x02, 0x00, 0x00, 0x00, 0x00, 0x01,
        ]));
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()?;
        let system_url = format!("https://127.0.0.1:{port}/redfish/v1/Systems/System_0");
        let mut original_order = redfish.get_system().await?.boot.boot_order;
        assert!(!redfish.is_boot_order_setup(legacy_target).await?);
        redfish.set_boot_order_dpu_first(legacy_target).await?;
        let pending: serde_json::Value = http
            .get(format!("{system_url}/Settings"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(pending["Boot"]["BootOrder"][0], "Boot000D");
        http.patch(&system_url)
            .json(&serde_json::json!({"Boot": {"BootOrder": pending["Boot"]["BootOrder"]}}))
            .send()
            .await?
            .error_for_status()?;
        assert!(redfish.is_boot_order_setup(legacy_target).await?);

        // Boot0001 precedes Boot0005 in the collection and becomes first in
        // BootOrder too, so a label-only setter or verifier picks the decoy.
        original_order.retain(|reference| reference != "Boot0001");
        original_order.insert(0, "Boot0001".to_string());
        let new_name = concat!(
            "(S22/B1/D0/F0) UEFI HTTP IPv4 Nvidia Network Adapter - ",
            "02:00:00:00:00:01 - 020000000001"
        );
        // A present path must make matching independent of either label.
        for name in ["UEFI HTTPv4 (MAC:020000000001)", new_name] {
            http.patch(format!("{system_url}/BootOptions/Boot0005"))
                .json(&serde_json::json!({
                    "DisplayName": name,
                    "UefiDevicePath": "PciRoot(0x16)/MAC(020000000001,0x1)/IPv4(0.0.0.0)/Uri()",
                }))
                .send()
                .await?
                .error_for_status()?;
            // Display names are not identities: a different first device may
            // have the same label as the intended HTTP option.
            http.patch(format!("{system_url}/BootOptions/{}", original_order[0]))
                .json(&serde_json::json!({"DisplayName": name}))
                .send()
                .await?
                .error_for_status()?;
            http.patch(&system_url)
                .json(&serde_json::json!({"Boot": {"BootOrder": original_order}}))
                .send()
                .await?
                .error_for_status()?;
            assert!(!redfish.is_boot_order_setup(target).await?, "{name}");
            let status = redfish.machine_setup_status(Some(target)).await?;
            let diff = status
                .diffs
                .iter()
                .find(|diff| diff.key == "boot_first")
                .unwrap();
            assert_eq!(diff.expected, format!("Boot0005 ({name})"));
            assert_eq!(diff.actual, format!("Boot0001 ({name})"));
            redfish.set_boot_order_dpu_first(target).await?;

            let pending: serde_json::Value = http
                .get(format!("{system_url}/Settings"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let mut expected = original_order.clone();
            expected.retain(|reference| reference != "Boot0005");
            expected.insert(0, "Boot0005".to_string());
            assert_eq!(pending["Boot"]["BootOrder"], serde_json::json!(expected));

            // The mock cannot reboot: explicitly apply the pending order.
            http.patch(&system_url)
                .json(&serde_json::json!({"Boot": {"BootOrder": expected}}))
                .send()
                .await?
                .error_for_status()?;
            assert!(redfish.is_boot_order_setup(target).await?, "{name}");
        }

        let missing = libredfish::BootInterfaceRef::Mac(mac_address::MacAddress::new([
            0x02, 0x00, 0x00, 0x00, 0x00, 0xFF,
        ]));
        let error = redfish
            .set_boot_order_dpu_first(missing)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("UefiDevicePath"), "{error}");
        assert!(error.contains("MAC(020000000001,0x1)"), "{error}");

        let network_path = "PciRoot(0x16)/MAC(020000000001,0x1)/IPv4(0.0.0.0)";
        for path in [
            format!("{network_path}/Uri(https://test-user:DO_NOT_LOG@boot.example.test/boot.efi)"),
            format!("{network_path}/Uri(https://boot.example.test/boot.efi?sig=DO_NOT_LOG)"),
            format!("{network_path}/Uri(https://boot.example.test/DO_NOT_LOG"),
            format!("{network_path}/Uri(https://boot.example.test/Uri(DO_NOT_LOG))"),
            format!("{network_path}/uRI(https://boot.example.test/DO_NOT_LOG)"),
            "Uri(https://boot.example.test/DO_NOT_LOG)".to_string(),
        ] {
            http.patch(format!("{system_url}/BootOptions/Boot0005"))
                .json(&serde_json::json!({"UefiDevicePath": path}))
                .send()
                .await?
                .error_for_status()?;
            let error = redfish
                .set_boot_order_dpu_first(missing)
                .await
                .unwrap_err()
                .to_string();
            assert!(!error.contains("DO_NOT_LOG"), "boot URI payload leaked");
            assert!(!error.contains("boot.example.test"), "boot URL host leaked");
            assert!(error.contains("Uri(<redacted>)"));
        }
    }

    // Exercise set_boot_override on vendors that support the bare (no URI)
    // override variant via the standard Redfish Boot block PATCH. The mockup
    // doesn't validate the PATCH body -- this just verifies the call path
    // compiles, dispatches to the right impl, and reaches a writable endpoint.
    //
    // Excluded:
    //   gbswitch + liteon: mockups don't model the boot-config endpoints
    //   dell/dell_multi_dpu: tested separately below (BIOS-attribute path)
    //   lenovo: returns NotSupported (tested separately below)
    //   hpe: returns NotSupported when http_boot_uri is absent (BIOS-attribute
    //        path via UrlBootFile is the only HPE-functional mechanism;
    //        BootSourceOverride PATCHes are rejected by iLO 6 firmware)
    if vendor_dir != "dell"
        && vendor_dir != "dell_multi_dpu"
        && vendor_dir != "lenovo"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
        && vendor_dir != "nvidia_gbswitch"
        && vendor_dir != "hpe"
    {
        // Bare override (no mode, no URI). Matches what boot_once/boot_first
        // do internally for backwards-compatible callers.
        redfish
            .set_boot_override(libredfish::BootOverride {
                target: libredfish::BootSourceOverrideTarget::Pxe,
                enabled: libredfish::BootSourceOverrideEnabled::Once,
                mode: None,
                http_boot_uri: None,
            })
            .await?;

        // Full override with explicit UEFI mode and a pinned HTTP boot URI.
        // This is the new capability -- pinning the URL via the BMC so the host
        // doesn't have to rely on DHCP option 67.
        redfish
            .set_boot_override(libredfish::BootOverride {
                target: libredfish::BootSourceOverrideTarget::UefiHttp,
                enabled: libredfish::BootSourceOverrideEnabled::Continuous,
                mode: Some(libredfish::BootSourceOverrideMode::UEFI),
                http_boot_uri: Some(
                    "http://example.invalid/public/blobs/internal/x86_64/ipxe.efi".to_string(),
                ),
            })
            .await?;
    }

    // HPE uses the UrlBootFile BIOS-attribute path. The mockup accepts the
    // PATCH (default 204 No Content), and the impl returns Ok(None) since HPE
    // doesn't surface a job ID for BIOS attribute changes. Bare override (no
    // URI) returns NotSupported on HPE -- we only test the URI-supplied path.
    if vendor_dir == "hpe" {
        redfish
            .set_boot_override(libredfish::BootOverride {
                target: libredfish::BootSourceOverrideTarget::UefiHttp,
                enabled: libredfish::BootSourceOverrideEnabled::Continuous,
                mode: Some(libredfish::BootSourceOverrideMode::UEFI),
                http_boot_uri: Some(
                    "http://example.invalid/public/blobs/internal/x86_64/ipxe.efi".to_string(),
                ),
            })
            .await?;

        verify_hpe_checked_bios_write(redfish.as_ref()).await?;
        verify_hpe_checked_boot_order(redfish.as_ref()).await?;
        verify_hpe_http_boot(redfish.as_ref()).await?;

        // Existing task callers need the firmware's reason for a 403, even
        // though task payloads must not be echoed to the debug log.
        let (result, trace) = capture_network_debug(redfish.get_task("unlicensed")).await;
        let Err(libredfish::RedfishError::HTTPErrorCode {
            status_code,
            response_body,
            ..
        }) = result
        else {
            anyhow::bail!("expected the iLO task's HTTP error")
        };
        assert_eq!(status_code, reqwest::StatusCode::FORBIDDEN);
        assert!(response_body.to_ascii_lowercase().contains("not licensed"));
        let body: serde_json::Value = serde_json::from_str(&response_body)?;
        let message_id = "iLO.2.15.LicenseKeyRequired";
        assert_eq!(
            body["error"]["@Message.ExtendedInfo"][0]["MessageId"],
            message_id
        );
        assert!(trace.contains("RX 403"));
        assert!(!trace.contains(message_id));
    }

    // Dell mockups use the patch_response.json side-file mechanism in the
    // Python mockup server to simulate real iDRAC responses to PATCH
    // /Bios/Settings:
    //   - `dell` mockup: returns 202 + Location header → impl parses the
    //     job ID out of Location and returns Ok(Some(job_id)). Exercises
    //     the success path.
    //   - `dell_multi_dpu` mockup: returns 400 with the Dell-specific SYS410
    //     MessageId in the body → impl translates that to NotSupported.
    //     Exercises the read-only-attribute failure path.
    if vendor_dir == "dell" {
        match redfish
            .set_boot_override(libredfish::BootOverride {
                target: libredfish::BootSourceOverrideTarget::UefiHttp,
                enabled: libredfish::BootSourceOverrideEnabled::Continuous,
                mode: Some(libredfish::BootSourceOverrideMode::UEFI),
                http_boot_uri: Some("http://example.invalid/ipxe.efi".to_string()),
            })
            .await
        {
            Ok(Some(job_id)) => {
                assert_eq!(
                    job_id, "JID_900000000001",
                    "Expected job ID parsed from mockup's Location header"
                );
            }
            other => panic!(
                "Expected Ok(Some(job_id)) for {vendor_dir}, got {:?}",
                other.map(Some)
            ),
        }
    }

    // dell_multi_dpu (mockup-simulated SYS410 lock) and lenovo (no impl)
    // both return NotSupported.
    if vendor_dir == "dell_multi_dpu" || vendor_dir == "lenovo" {
        match redfish
            .set_boot_override(libredfish::BootOverride {
                target: libredfish::BootSourceOverrideTarget::UefiHttp,
                enabled: libredfish::BootSourceOverrideEnabled::Continuous,
                mode: Some(libredfish::BootSourceOverrideMode::UEFI),
                http_boot_uri: Some("http://example.invalid/ipxe.efi".to_string()),
            })
            .await
        {
            Err(libredfish::RedfishError::NotSupported(_)) => {}
            other => panic!(
                "Expected NotSupported for {vendor_dir}, got {:?}",
                other.map(|_| ())
            ),
        }
    }

    if vendor_dir != "delta_powershelf" {
        redfish
            .power(libredfish::SystemPowerControl::ForceRestart)
            .await?;
    }

    if vendor_dir != "liteon_powershelf" && vendor_dir != "delta_powershelf" {
        redfish
            .lockdown(libredfish::EnabledDisabled::Enabled)
            .await?;
    }

    if vendor_dir != "delta_powershelf" {
        redfish
            .power(libredfish::SystemPowerControl::GracefulRestart)
            .await?;
    }
    if vendor_dir == "lenovo" {
        assert!(redfish.lockdown_status().await?.is_fully_enabled());
    }
    if vendor_dir != "nvidia_gh200"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        let tm = redfish.get_thermal_metrics().await?;
        if vendor_dir == "nvidia_gb200" || vendor_dir == "nvidia_vera_rubin" {
            assert!(tm.leak_detectors.is_some());
        }
        if vendor_dir != "nvidia_gbswitch" {
            _ = redfish.get_power_metrics().await?;
        }
    }
    if vendor_dir != "supermicro"
        && vendor_dir != "liteon_powershelf"
        && vendor_dir != "delta_powershelf"
    {
        _ = redfish.get_system_event_log().await?;
    }

    if vendor_dir == "nvidia_viking" {
        let gpus = redfish.get_gpu_sensors().await?;
        for gpu in gpus {
            for sensor in gpu.sensors {
                assert!(sensor.reading.is_some());
                assert!(sensor.reading_type.is_some());
            }
        }
    }

    if vendor_dir == "nvidia_gb200" {
        let component_int = redfish.get_component_integrities().await?;
        assert_eq!(component_int.members.len(), 11);

        let firmware = redfish
            .get_firmware_for_component("HGX_IRoT_GPU_0")
            .await
            .unwrap();
        let firmare_expected = redfish.get_firmware("HGX_FW_GPU_0").await.unwrap();
        assert_eq!(firmware.version.unwrap(), firmare_expected.version.unwrap());

        let firmware = redfish
            .get_firmware_for_component("HGX_IRoT_GPU_1")
            .await
            .unwrap();
        let firmare_expected = redfish.get_firmware("HGX_FW_GPU_1").await.unwrap();
        assert_eq!(firmware.version.unwrap(), firmare_expected.version.unwrap());

        let firmware = redfish.get_firmware_for_component("ERoT_BMC_0").await;
        assert!(firmware.is_err());

        let chassis_cbc0 = redfish.get_chassis("CBC_0").await.unwrap();
        let vendor = chassis_cbc0.oem.unwrap();
        let nvidia = vendor.nvidia.unwrap();
        assert_eq!(nvidia.chassis_physical_slot_number.unwrap(), 1);
        assert_eq!(nvidia.compute_tray_index.unwrap(), 3);
        assert_eq!(nvidia.revision_id.unwrap(), 2);
        assert_eq!(nvidia.topology_id.unwrap(), 4);
    }

    if vendor_dir == "dell" {
        let firmware = redfish.get_firmware_for_component("ERoT_BMC_0").await;
        assert!(firmware.is_err());
    }

    test_vendor_collection_count!(
        redfish,
        vendor_dir,
        get_accounts,
        [
            ("nvidia_viking", 3),
            ("dell", 16),
            ("lenovo", 1),
            ("supermicro", 2),
            ("nvidia_gb200", 4),
            ("nvidia_vera_rubin", 4),
            ("dell_multi_dpu", 16),
            ("hpe", 2),
        ]
    )?;

    test_vendor_collection_count!(
        redfish,
        vendor_dir,
        get_drives_metrics,
        [
            ("nvidia_viking", 0), // drives are not stored properly
            ("dell", 3),
            ("lenovo", 4),
            ("supermicro", 8),
            ("nvidia_gb200", 9),
            ("nvidia_vera_rubin", 9),
            ("dell_multi_dpu", 2),
            ("hpe", 18),
        ]
    )?;

    test_vendor_collection_count!(
        redfish,
        vendor_dir,
        pcie_devices,
        [
            ("nvidia_viking", 12),
            ("dell", 13),
            ("lenovo", 15),
            ("supermicro", 26),
            ("nvidia_gb200", 0), // have no pcie devices
            ("nvidia_vera_rubin", 0),
            ("dell_multi_dpu", 10),
            ("hpe", 6),
        ]
    )?;
    if vendor_dir != "liteon_powershelf" && vendor_dir != "delta_powershelf" {
        resource_tests(redfish.as_ref()).await?;
    }

    Ok(())
}

async fn resource_tests(redfish: &dyn Redfish) -> Result<(), anyhow::Error> {
    #[allow(clippy::enum_variant_names)]
    pub enum UriType {
        ODataId(ODataId),
        OptionODataId(Option<ODataId>),
    }
    fn verify_collection<T: serde::de::DeserializeOwned + IsResource>(
        col: &ResourceCollection<T>,
        vendor: RedfishVendor,
    ) {
        assert_eq!(
            col.count as usize - col.failed_to_deserialize_count as usize,
            col.members.len()
        );
        let collection_type = col
            .odata
            .clone()
            .odata_type
            .split(".")
            .last()
            .unwrap_or_default()
            .replace("Collection", "");
        for m in &col.members {
            let member_odata_type = m.odata_type();
            let member_odata_type = member_odata_type
                .split(".")
                .last()
                .unwrap_or("unknown-type");
            // viking's mockup data contains some chassis w.o @odata.type, until we clean up mockup data we
            // need to bypass that case
            if member_odata_type.is_empty() && vendor == RedfishVendor::AMI {
                continue;
            }
            assert_eq!(collection_type, member_odata_type);
        }
    }
    async fn test_type<T>(
        redfish: &dyn Redfish,
        uri: UriType,
        vendor: RedfishVendor,
    ) -> Result<ResourceCollection<T>, anyhow::Error>
    where
        T: serde::de::DeserializeOwned + IsResource,
    {
        let id: ODataId = match uri {
            UriType::ODataId(x) => x,
            UriType::OptionODataId(x) => match x {
                Some(x) => x,
                None => return Err(anyhow!("Uri is none Option<ODataId>")),
            },
        };

        match redfish.get_collection(id).await.and_then(|c| c.try_get()) {
            Ok(x) => {
                verify_collection(&x, vendor);
                Ok(x)
            }
            Err(e) => Err(anyhow!(e.to_string())),
        }
    }

    let service_root = redfish.get_service_root().await?;
    assert!(service_root.vendor().is_some());
    let vendor = service_root.vendor().unwrap();
    let _managers_rc = test_type::<Manager>(
        redfish,
        UriType::OptionODataId(service_root.managers.clone()),
        vendor,
    )
    .await?;
    let chassis_rc = test_type::<Chassis>(
        redfish,
        UriType::OptionODataId(service_root.chassis.clone()),
        vendor,
    )
    .await?;
    let _systems_rc = test_type::<ComputerSystem>(
        redfish,
        UriType::OptionODataId(service_root.systems.clone()),
        vendor,
    )
    .await?;

    let chassis_id = match vendor {
        RedfishVendor::Lenovo | RedfishVendor::Supermicro | RedfishVendor::Hpe => "1",
        RedfishVendor::LenovoAMI => "Self",
        RedfishVendor::AMI => "DGX",
        RedfishVendor::NvidiaDpu => "Card1",
        RedfishVendor::Dell => "System.Embedded.1",
        RedfishVendor::P3809 => {
            let mut result = "BMC_0";
            for x in chassis_rc.members.clone() {
                if x.id.unwrap_or_default().contains("MGX_NVSwitch_0") {
                    result = "MGX_NVSwitch_0";
                    break;
                }
            }
            result
        }
        RedfishVendor::NvidiaGH200 => "BMC_0",
        RedfishVendor::NvidiaGBx00 | RedfishVendor::VeraRubin => "Chassis_0", // this is not the catch-all chassis id, gb200 redfish is not structured to aggregate into one chassis id
        RedfishVendor::NvidiaGBSwitch => "MGX_NVSwitch_0",
        _ => return Err(anyhow!("Unknown vendor could not identify chassis")),
    };
    if vendor != RedfishVendor::NvidiaDpu {
        let ch = match chassis_rc
            .members
            .clone()
            .into_iter()
            .find(|c| c.id.clone().unwrap_or_default() == chassis_id)
        {
            Some(x) => x,
            None => return Err(anyhow!("Chassis with id {} not found", chassis_id)),
        };

        if let Some(pcie_devs_oid) = ch.pcie_devices.as_ref() {
            debug!("Testing pcie_devices");
            let _pcie_devs_rc = test_type::<PCIeDevice>(
                redfish,
                UriType::ODataId(pcie_devs_oid.to_owned()),
                vendor,
            )
            .await?;
        }

        if let Some(nw_adapters_oid) = ch.network_adapters.as_ref() {
            debug!("Testing network_adapters");
            let _nw_adapter_rc = test_type::<NetworkAdapter>(
                redfish,
                UriType::ODataId(nw_adapters_oid.to_owned()),
                vendor,
            )
            .await?;
        }

        let sys = redfish.get_system().await?;
        let sys2 = redfish
            .get_resource(sys.odata.odata_id.into())
            .await
            .and_then(|t| t.try_get::<ComputerSystem>())?;

        assert_eq!(sys.model.as_ref(), sys2.model.as_ref());
        assert_eq!(sys.id, sys2.id);

        if let Some(sys_ethernet_interfaces_id) = sys.ethernet_interfaces.as_ref() {
            debug!("Testing system.ethernet_interfaces");
            let nw_ethernet_rc = test_type::<EthernetInterface>(
                redfish,
                UriType::ODataId(sys_ethernet_interfaces_id.to_owned()),
                vendor,
            )
            .await?;
            debug!("{} ethernet_interfaces found", nw_ethernet_rc.count);
        }
    }
    Ok(())
}

fn test_python_venv() -> Result<(), anyhow::Error> {
    let venv_dir = get_tmp_dir();
    let venv_out = Command::new("python3")
        .arg("-m")
        .arg("venv")
        .arg(&venv_dir)
        .output()
        .context("Is 'python3' on your $PATH?")?;
    if !venv_out.status.success() {
        eprintln!("*** Python virtual env creation failed:");
        eprintln!("\tSTDOUT: {}", String::from_utf8_lossy(&venv_out.stdout));
        eprintln!("\tSTDERR: {}", String::from_utf8_lossy(&venv_out.stderr));
        std::fs::remove_dir_all(venv_dir.clone())?;
        return Err(anyhow!(
            "Failed running 'python3 -m venv {}. Exit code {}",
            venv_dir.clone().display(),
            venv_out.status.code().unwrap_or(-1),
        ));
    }

    std::fs::remove_dir_all(venv_dir)?;
    Ok(())
}

/// Create a python virtualenv to install our requirements into.
/// Return the path of pip
fn create_python_venv() -> Result<PathBuf, anyhow::Error> {
    let venv_dir = env::temp_dir().join(PYTHON_VENV_DIR);
    let venv_out = Command::new("python3")
        .arg("-m")
        .arg("venv")
        .arg(&venv_dir)
        .output()
        .context("Is 'python3' on your $PATH?")?;
    if !venv_out.status.success() {
        eprintln!("*** Python virtual env creation failed:");
        eprintln!("\tSTDOUT: {}", String::from_utf8_lossy(&venv_out.stdout));
        eprintln!("\tSTDERR: {}", String::from_utf8_lossy(&venv_out.stderr));
        return Err(anyhow!(
            "Failed running 'python3 -m venv {}. Exit code {}",
            venv_dir.display(),
            venv_out.status.code().unwrap_or(-1),
        ));
    }

    Ok(venv_dir.join("bin/pip"))
}

fn install_python_requirements(pip: PathBuf) -> Result<(), anyhow::Error> {
    let req_path = PathBuf::from(ROOT_DIR)
        .join("tests")
        .join("requirements.txt");
    let output = Command::new(&pip)
        .arg("install")
        .arg("-q")
        .arg("--requirement")
        .arg(&req_path)
        .output()?;
    if !output.status.success() {
        eprintln!("*** pip install failed:");
        eprintln!("\tSTDOUT: {}", String::from_utf8_lossy(&output.stdout));
        eprintln!("\tSTDERR: {}", String::from_utf8_lossy(&output.stderr));
        return Err(anyhow!(
            "Failed running '{} install -q --requirement {}. Exit code {}",
            pip.display(),
            req_path.display(),
            output.status.code().unwrap_or(-1),
        ));
    }
    Ok(())
}

struct MockupServer {
    vendor_dir: &'static str,
    port: &'static str,
    extra_args: &'static [&'static str],
    python: PathBuf,

    process: Option<Child>,
}

impl Drop for MockupServer {
    fn drop(&mut self) {
        if self.process.is_none() {
            return;
        }
        self.process.take().unwrap().kill().unwrap();
        sleep(Duration::from_secs(1)); // let it stop
    }
}

impl MockupServer {
    fn start(&mut self) -> Result<(), anyhow::Error> {
        // For extra debugging edit redfishMockupServer.py change the log level at the top
        self.process = Some(
            Command::new(&self.python)
                .current_dir(PathBuf::from(ROOT_DIR).join("tests"))
                .arg("redfishMockupServer.py")
                .arg("--port")
                .arg(self.port)
                .arg("--dir")
                .arg(format!("mockups/{}/", self.vendor_dir))
                .arg("--ssl")
                .arg("--cert")
                .arg("cert.pem")
                .arg("--key")
                .arg("key.pem")
                .args(self.extra_args)
                .spawn()?,
        );
        sleep(Duration::from_secs(1)); // let it start
        Ok(())
    }
}

fn get_tmp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp_dir = format!("{}-{}-{}", PYTHON_VENV_DIR, std::process::id(), nanos);
    env::temp_dir().join(&temp_dir)
}
