use crate::{defaults::is_empty_optional_vec, utils::is_blank_optional_string};

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConfigPaths {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home_path: String,
    pub config_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub storage_path: String,
    pub config_file_path: String,
    pub sources_file_path: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub mapping_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_empty_optional_vec")]
    pub mapping_files_used: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub template_file_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_empty_optional_vec")]
    pub template_files_used: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub failover_file_path: Option<String>,
    pub api_proxy_file_path: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub custom_stream_response_path: Option<String>,
}
