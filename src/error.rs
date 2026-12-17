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
use reqwest::StatusCode;
use std::fmt;

use crate::model::InvalidValueError;

#[derive(thiserror::Error, Debug)]
pub enum RedfishError {
    #[error("Network error talking to BMC at {url}. {source}")]
    NetworkError { url: String, source: reqwest::Error },

    #[error("HTTP {status_code} at {url}: {response_body}")]
    HTTPErrorCode {
        url: String,
        status_code: StatusCode,
        response_body: String,
    },

    #[error("Could not deserialize response from {url}. Body: {body}. {source}")]
    JsonDeserializeError {
        url: String,
        body: String,
        source: serde_json::Error,
    },

    #[error("Could not serialize request body for {url}. Obj: {object_debug}. {source}")]
    JsonSerializeError {
        url: String,
        object_debug: String,
        source: serde_json::Error,
    },

    #[error("Remote returned empty body")]
    NoContent,

    #[error("Remote returned empty header")]
    NoHeader,

    #[error("No such boot option {0}")]
    MissingBootOption(String),

    /// Firmware changed the persistent order (or the System revision for HPE
    /// IPv6) during both discovery attempts.
    /// No write was sent; retry discovery on a later poll without resetting the host.
    #[error("Firmware boot order or System revision changed during discovery; no boot order was written")]
    BootOrderChanged,

    /// The System read did not supply a usable revision for an IPv6 write.
    /// No PATCH was sent. This persists if firmware never supplies a usable ETag;
    /// reread before retrying, without resetting the host.
    #[error("System revision is unavailable; no boot order was written")]
    BootOrderRevisionUnavailable,

    /// iLO refused the IPv6 PATCH during POST. Read the order on a later poll
    /// before retrying; this does not indicate that a reboot should be requested.
    #[error("iLO refused the boot-order write during POST")]
    BootOrderWriteDuringPost,

    #[error("UnnecessaryOperation such as trying to turn on a machine that is already on.")]
    UnnecessaryOperation,

    #[error("Missing key {key} in JSON at {url}")]
    MissingKey { key: String, url: String },

    #[error("Key {key} should be {expected_type} at {url}")]
    InvalidKeyType {
        key: String,
        expected_type: String,
        url: String,
    },

    #[error("Field {field} parse error at {url}: {err}")]
    InvalidValue {
        url: String,
        field: String,
        err: InvalidValueError,
    },

    #[error("BMC is locked down, operation cannot be applied. Disable lockdown and retry.")]
    Lockdown,

    #[error("BMC vendor does not support this operation: {0}")]
    NotSupported(String),

    #[error("Could not find user with UserName matching '{0}'")]
    UserNotFound(String),

    #[error("Reqwest error: '{0}'")]
    ReqwestError(#[from] reqwest::Error),

    #[error("Issue with file: {0}")]
    FileError(String),

    #[error("Could not identify BMC vendor")]
    MissingVendor,

    #[error("Password change required")]
    PasswordChangeRequired { account_uri: Option<String> },

    #[error("Maximum amount of user accounts reached. Delete one to continue.")]
    TooManyUsers,

    #[error("Expected type: {expected}, actual: {actual}. Resource type: {resource_type}, resource uri: {resource_uri}")]
    TypeMismatch {
        expected: String,
        actual: String,
        resource_type: String,
        resource_uri: String,
    },

    #[error("DPU not found")]
    NoDpu, // suport zero-dpu, but warn about it too

    #[error("Error: {error}")]
    GenericError { error: String },
}

/// A failed firmware read. Formatting this error does not print the request
/// URL, firmware content, or a parser message quoting a value. Inspect the
/// inner error explicitly for details; its fields and formatting may contain
/// credentials. It is deliberately not part of the formatted error chain.
pub struct FirmwareReadError(pub RedfishError);

impl fmt::Display for FirmwareReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            RedfishError::HTTPErrorCode { status_code, .. } => {
                write!(f, "firmware read failed: HTTP {status_code}")
            }
            RedfishError::JsonDeserializeError { .. } => {
                f.write_str("could not decode the firmware response")
            }
            _ => f.write_str("firmware read failed"),
        }
    }
}

impl fmt::Debug for FirmwareReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for FirmwareReadError {}

/// Whether a failed operation could already have changed firmware.
#[derive(thiserror::Error, Debug)]
pub enum FirmwareWriteError {
    /// The request was rejected before the PATCH could reach firmware.
    #[error("no firmware write was sent: {0}")]
    NotSent(#[source] RedfishError),
    /// Dispatch may have reached firmware, but no HTTP response is available.
    /// A failure here does not establish that the original write can be replayed.
    #[error("firmware write attempted: {0}")]
    Attempted(#[source] RedfishError),
}

impl FirmwareWriteError {
    /// Request preparation can fail with an error containing a custom header value.
    pub(crate) fn not_sent(error: RedfishError) -> Self {
        Self::NotSent(match error {
            RedfishError::ReqwestError(source) => RedfishError::ReqwestError(source.without_url()),
            RedfishError::InvalidValue { .. } => RedfishError::InvalidValue {
                url: "firmware PATCH".into(),
                field: "request header".into(),
                err: InvalidValueError("invalid header value".into()),
            },
            _ => RedfishError::GenericError {
                error: "could not prepare the firmware PATCH".into(),
            },
        })
    }
}

impl RedfishError {
    /// Returns `true` if the operation failed due to missing authentication or
    /// invalid credentials
    ///
    /// This is method on `RedfishError` in order to preserve the full error
    /// details in `RedfishError::HttpErrorCode`
    pub fn is_unauthorized(&self) -> bool {
        // clippy wants use of matches! macro
        matches!(self, RedfishError::HTTPErrorCode {
                url: _,
                status_code,
                response_body: _,
            } if *status_code == StatusCode::UNAUTHORIZED
                || *status_code == StatusCode::FORBIDDEN)
    }

    pub fn not_found(&self) -> bool {
        // clippy wants use of matches! macro
        matches!(self, RedfishError::HTTPErrorCode {
                url: _,
                status_code,
                response_body: _,
            } if *status_code == StatusCode::NOT_FOUND)
    }
}
