use crate::model::ConfigInputDto;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetupSourceTestRequestDto {
    pub input: ConfigInputDto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupSourceTestResult {
    Ok,
    WrongLogin,
    AccountExpired,
    AccountDisabled,
    NotReachable,
    Timeout,
    NotAPlaylist,
    InvalidAddress,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupSourceTestResponseDto {
    pub result: SetupSourceTestResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}
