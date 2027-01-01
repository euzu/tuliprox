use crate::defaults::{
    default_as_true, default_token_ttl_mins, default_user_file_path, default_user_group_file_path,
    is_blank_or_default_user_file_path, is_blank_or_default_user_group_file_path, is_default_token_ttl_mins, is_true,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WebAuthConfigDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    pub issuer: String,
    pub secret: String,
    #[serde(default = "default_token_ttl_mins", skip_serializing_if = "is_default_token_ttl_mins")]
    pub token_ttl_mins: u32,
    #[serde(default = "default_user_file_path", skip_serializing_if = "is_blank_or_default_user_file_path")]
    pub userfile: Option<String>,
    #[serde(
        default = "default_user_group_file_path",
        skip_serializing_if = "is_blank_or_default_user_group_file_path"
    )]
    pub groupfile: Option<String>,
}

impl Default for WebAuthConfigDto {
    fn default() -> Self {
        Self {
            enabled: default_as_true(),
            issuer: String::new(),
            secret: String::new(),
            token_ttl_mins: default_token_ttl_mins(),
            userfile: None,
            groupfile: None,
        }
    }
}

impl WebAuthConfigDto {
    pub fn is_empty(&self) -> bool {
        let empty = WebAuthConfigDto::default();
        self.enabled == empty.enabled
            && self.token_ttl_mins == empty.token_ttl_mins
            && self.issuer.trim().is_empty()
            && self.secret.trim().is_empty()
            && is_blank_or_default_user_file_path(&self.userfile)
            && is_blank_or_default_user_group_file_path(&self.groupfile)
    }

    /// Replace a non-empty signing secret with [`super::REDACTED_SECRET`].
    pub fn redact_secrets(&mut self) { super::redact_secret_value(&mut self.secret); }

    /// Put back the stored signing secret when the client returned [`super::REDACTED_SECRET`].
    pub fn restore_redacted_secrets(&mut self, current: &Self) {
        super::restore_redacted_secret_value(&mut self.secret, &current.secret);
    }
}
