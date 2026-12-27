use crate::{
    error::Error,
    services::{get_base_href, request_get, request_post_raw},
};
use log::error;
use serde::Deserialize;
use shared::{
    model::{ConfigInputDto, SetupSourceTestRequestDto, SetupSourceTestResponseDto},
    utils::concat_path_leading_slash,
};

/// Why a source test did not deliver a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupSourceTestError {
    /// Another test is already running (the endpoint answers 409).
    AlreadyRunning,
    /// The request did not reach the endpoint or its answer could not be read.
    RequestFailed,
}

/// The `status` field of `/healthcheck`. The setup server answers `setup`, the running server `ok`.
#[derive(Debug, Deserialize)]
struct HealthcheckStatusDto {
    #[serde(default)]
    status: String,
}

pub struct SetupService {
    test_source_path: String,
}

impl SetupService {
    pub fn new() -> Self {
        let base_href = get_base_href();
        Self { test_source_path: concat_path_leading_slash(&base_href, "api/v1/setup/test-source") }
    }

    /// Sends one source test for the setup wizard. One call is one request; nothing is retried here.
    pub async fn test_source(&self, input: ConfigInputDto) -> Result<SetupSourceTestResponseDto, SetupSourceTestError> {
        let payload = SetupSourceTestRequestDto { input };
        let response = request_post_raw(&self.test_source_path, payload).await.map_err(|err| {
            error!("Setup source test request failed: {err}");
            SetupSourceTestError::RequestFailed
        })?;
        match response.status {
            200 => serde_json::from_str::<SetupSourceTestResponseDto>(&response.body).map_err(|err| {
                error!("Setup source test answer could not be read: {err}");
                SetupSourceTestError::RequestFailed
            }),
            409 => Err(SetupSourceTestError::AlreadyRunning),
            status => {
                error!("Setup source test answered with status {status}");
                Err(SetupSourceTestError::RequestFailed)
            }
        }
    }

    /// The `status` of a `/healthcheck` answer at `url`.
    pub async fn healthcheck_status(&self, url: &str) -> Result<String, Error> {
        let status = request_get::<HealthcheckStatusDto>(url, None, None).await?;
        Ok(status.map_or_else(String::new, |status| status.status))
    }
}

impl Default for SetupService {
    fn default() -> Self { Self::new() }
}
