//! Minimal Windows Filtering Platform (WFP) and IP Helper FFI bindings used by
//! `killswitch::wfp` so `crates/service` needs no extra Cargo dependencies.

#![cfg(windows)]
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;
use winapi::shared::guiddef::GUID;
use winapi::shared::minwindef::{BOOL, DWORD};
use winapi::um::winnt::HANDLE;

pub const RPC_C_AUTHN_WINNT: u32 = 10;
pub const FWPM_SESSION_FLAG_DYNAMIC: u32 = 0x0000_0001;
pub const FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT: u32 = 0x0000_0008;

pub const FWP_ACTION_BLOCK: u32 = 0x0000_1001;
pub const FWP_ACTION_PERMIT: u32 = 0x0000_1002;

pub const FWP_UINT8: u32 = 1;
pub const FWP_UINT16: u32 = 2;
pub const FWP_UINT32: u32 = 3;
pub const FWP_BYTE_BLOB_TYPE: u32 = 12;
pub const FWP_V4_ADDR_MASK: u32 = 0x0100;
pub const FWP_V6_ADDR_MASK: u32 = 0x0101;

pub const FWP_MATCH_EQUAL: u32 = 0;
pub const FWP_MATCH_FLAGS_ALL_SET: u32 = 6;

pub const FWP_CONDITION_FLAG_IS_LOOPBACK: u32 = 0x0000_0001;

pub const IPPROTO_ICMP: u8 = 1;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;
pub const IPPROTO_ICMPV6: u8 = 58;

pub const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> GUID {
    GUID {
        Data1: d1,
        Data2: d2,
        Data3: d3,
        Data4: d4,
    }
}

/// `FWPM_LAYER_ALE_AUTH_CONNECT_V4` (`c38d57d1-05a7-4c33-904f-7fbceee60e82`)
pub const FWPM_LAYER_ALE_AUTH_CONNECT_V4: GUID = guid(
    0xc38d_57d1,
    0x05a7,
    0x4c33,
    [0x90, 0x4f, 0x7f, 0xbc, 0xee, 0xe6, 0x0e, 0x82],
);

/// `FWPM_LAYER_ALE_AUTH_CONNECT_V6` (`4a72393b-319f-44bc-84c3-ba54dcb3b6b4`)
pub const FWPM_LAYER_ALE_AUTH_CONNECT_V6: GUID = guid(
    0x4a72_393b,
    0x319f,
    0x44bc,
    [0x84, 0xc3, 0xba, 0x54, 0xdc, 0xb3, 0xb6, 0xb4],
);

/// `FWPM_CONDITION_ALE_APP_ID` (`d78e1e87-8644-4ea5-9437-d809ecefc971`)
pub const FWPM_CONDITION_ALE_APP_ID: GUID = guid(
    0xd78e_1e87,
    0x8644,
    0x4ea5,
    [0x94, 0x37, 0xd8, 0x09, 0xec, 0xef, 0xc9, 0x71],
);

/// `FWPM_CONDITION_FLAGS` (`632ce23b-5167-435c-86d7-e903684aa80c`)
pub const FWPM_CONDITION_FLAGS: GUID = guid(
    0x632c_e23b,
    0x5167,
    0x435c,
    [0x86, 0xd7, 0xe9, 0x03, 0x68, 0x4a, 0xa8, 0x0c],
);

/// `FWPM_CONDITION_LOCAL_INTERFACE_INDEX` (`667fd755-d695-434a-8af5-d3835a1259bc`)
pub const FWPM_CONDITION_LOCAL_INTERFACE_INDEX: GUID = guid(
    0x667f_d755,
    0xd695,
    0x434a,
    [0x8a, 0xf5, 0xd3, 0x83, 0x5a, 0x12, 0x59, 0xbc],
);

/// `FWPM_CONDITION_IP_PROTOCOL` (`3971ef2b-623e-4f9a-8cb1-6e79b806b9a7`)
pub const FWPM_CONDITION_IP_PROTOCOL: GUID = guid(
    0x3971_ef2b,
    0x623e,
    0x4f9a,
    [0x8c, 0xb1, 0x6e, 0x79, 0xb8, 0x06, 0xb9, 0xa7],
);

/// `FWPM_CONDITION_IP_LOCAL_PORT` (`0c1ba1af-5765-453f-af22-a8f791ac775b`)
/// Also holds `ICMP_TYPE` on ALE layers.
pub const FWPM_CONDITION_IP_LOCAL_PORT: GUID = guid(
    0x0c1b_a1af,
    0x5765,
    0x453f,
    [0xaf, 0x22, 0xa8, 0xf7, 0x91, 0xac, 0x77, 0x5b],
);

/// `FWPM_CONDITION_IP_REMOTE_PORT` (`c35a604d-d22b-4e1a-91b4-68f674ee674b`)
pub const FWPM_CONDITION_IP_REMOTE_PORT: GUID = guid(
    0xc35a_604d,
    0xd22b,
    0x4e1a,
    [0x91, 0xb4, 0x68, 0xf6, 0x74, 0xee, 0x67, 0x4b],
);

/// `FWPM_CONDITION_IP_REMOTE_ADDRESS` (`b235ae9a-1d64-49b8-a44c-5ff3d9095045`)
pub const FWPM_CONDITION_IP_REMOTE_ADDRESS: GUID = guid(
    0xb235_ae9a,
    0x1d64,
    0x49b8,
    [0xa4, 0x4c, 0x5f, 0xf3, 0xd9, 0x09, 0x50, 0x45],
);

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWPM_DISPLAY_DATA0 {
    pub name: *mut u16,
    pub description: *mut u16,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWP_BYTE_BLOB {
    pub size: u32,
    pub data: *mut u8,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWP_V4_ADDR_AND_MASK {
    pub addr: u32,
    pub mask: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWP_V6_ADDR_AND_MASK {
    pub addr: [u8; 16],
    pub prefixLength: u8,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub union FWP_VALUE0_DATA {
    pub uint8: u8,
    pub uint16: u16,
    pub uint32: u32,
    pub uint64: *mut u64,
    pub byteBlob: *mut FWP_BYTE_BLOB,
    pub v4AddrMask: *mut FWP_V4_ADDR_AND_MASK,
    pub v6AddrMask: *mut FWP_V6_ADDR_AND_MASK,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWP_VALUE0 {
    pub r#type: u32,
    pub value: FWP_VALUE0_DATA,
}

pub type FWP_CONDITION_VALUE0 = FWP_VALUE0;

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWPM_FILTER_CONDITION0 {
    pub fieldKey: GUID,
    pub matchType: u32,
    pub conditionValue: FWP_CONDITION_VALUE0,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct FWPM_ACTION0 {
    pub r#type: u32,
    pub filterType: GUID,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub union FWPM_FILTER0_CONTEXT {
    pub rawContext: u64,
    pub providerContextKey: GUID,
}

#[repr(C)]
pub struct FWPM_FILTER0 {
    pub filterKey: GUID,
    pub displayData: FWPM_DISPLAY_DATA0,
    pub flags: u32,
    pub providerKey: *mut GUID,
    pub providerData: FWP_BYTE_BLOB,
    pub layerKey: GUID,
    pub subLayerKey: GUID,
    pub weight: FWP_VALUE0,
    pub numFilterConditions: u32,
    pub filterCondition: *mut FWPM_FILTER_CONDITION0,
    pub action: FWPM_ACTION0,
    pub context: FWPM_FILTER0_CONTEXT,
    pub reserved: *mut GUID,
    pub filterId: u64,
    pub effectiveWeight: FWP_VALUE0,
}

#[repr(C)]
pub struct FWPM_SESSION0 {
    pub sessionKey: GUID,
    pub displayData: FWPM_DISPLAY_DATA0,
    pub flags: u32,
    pub txnWaitTimeoutInMSec: u32,
    pub processId: DWORD,
    pub sid: *mut c_void,
    pub username: *mut u16,
    pub kernelMode: BOOL,
}

#[repr(C)]
pub struct FWPM_PROVIDER0 {
    pub providerKey: GUID,
    pub displayData: FWPM_DISPLAY_DATA0,
    pub flags: u32,
    pub providerData: FWP_BYTE_BLOB,
    pub serviceName: *mut u16,
}

#[repr(C)]
pub struct FWPM_SUBLAYER0 {
    pub subLayerKey: GUID,
    pub displayData: FWPM_DISPLAY_DATA0,
    pub flags: u32,
    pub providerKey: *mut GUID,
    pub providerData: FWP_BYTE_BLOB,
    pub weight: u16,
}

#[link(name = "fwpuclnt")]
extern "system" {
    pub fn FwpmEngineOpen0(
        serverName: *const u16,
        authnService: u32,
        authIdentity: *mut c_void,
        session: *const FWPM_SESSION0,
        engineHandle: *mut HANDLE,
    ) -> DWORD;

    pub fn FwpmEngineClose0(engineHandle: HANDLE) -> DWORD;

    pub fn FwpmTransactionBegin0(engineHandle: HANDLE, flags: u32) -> DWORD;
    pub fn FwpmTransactionCommit0(engineHandle: HANDLE) -> DWORD;
    pub fn FwpmTransactionAbort0(engineHandle: HANDLE) -> DWORD;

    pub fn FwpmProviderAdd0(
        engineHandle: HANDLE,
        provider: *const FWPM_PROVIDER0,
        sd: *mut c_void,
    ) -> DWORD;

    pub fn FwpmSubLayerAdd0(
        engineHandle: HANDLE,
        subLayer: *const FWPM_SUBLAYER0,
        sd: *mut c_void,
    ) -> DWORD;

    pub fn FwpmFilterAdd0(
        engineHandle: HANDLE,
        filter: *const FWPM_FILTER0,
        sd: *mut c_void,
        id: *mut u64,
    ) -> DWORD;

    pub fn FwpmFilterDeleteById0(engineHandle: HANDLE, id: u64) -> DWORD;

    pub fn FwpmGetAppIdFromFileName0(fileName: *const u16, appId: *mut *mut FWP_BYTE_BLOB)
        -> DWORD;

    pub fn FwpmFreeMemory0(p: *mut *mut c_void);
}

#[link(name = "iphlpapi")]
extern "system" {
    pub fn ConvertInterfaceAliasToLuid(
        interfaceAlias: *const u16,
        interfaceLuid: *mut u64,
    ) -> DWORD;
    pub fn ConvertInterfaceLuidToIndex(
        interfaceLuid: *const u64,
        interfaceIndex: *mut u32,
    ) -> DWORD;
}
