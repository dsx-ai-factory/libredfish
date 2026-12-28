# libredfish

> [!WARNING]
> **NICo deprecated `libredfish` in v2.5.**
>
> The [BMC Driver Platform](https://docs.nvidia.com/infra-controller/documentation/architecture/redfish/bmc-driver-platform), built on [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish), is the default on NICo `main` and starting with v2.6. NICo will remove `libredfish` once the migration is complete.
>
> Please submit new features, hardware support, and bug fixes to [NICo's BMC drivers](https://github.com/dsx-ai-factory/infra-controller/tree/main/crates/bmc-drivers) or [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish), as appropriate. If a supported NICo release needs a `libredfish` fix, please name the affected release in your PR so we can review it for backporting.
>
> [Developer guide](https://docs.nvidia.com/infra-controller/documentation/reference/development/adding-support-for-new-hardware) · [Migration tracker](https://github.com/dsx-ai-factory/infra-controller/issues/5925)

Native Rust redfish library for https://redfish.dmtf.org/
