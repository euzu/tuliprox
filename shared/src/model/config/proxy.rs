use crate::{
    defaults::is_false,
    error::TuliproxError,
    utils::{is_blank_optional_str, is_blank_optional_string},
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfigDto {
    pub url: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub password: Option<String>,
}

/// One entry of the global `proxies:` list. A proxy either carries a `url` or is
/// marked `direct:`, and it names the providers, inputs and aliases it serves.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NamedProxyConfigDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub direct: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

fn prepare_proxy_fields(
    url: &mut String,
    username: &mut Option<String>,
    password: &mut Option<String>,
) -> Result<(), TuliproxError> {
    if username.is_some() || password.is_some() {
        if let (Some(raw_user), Some(raw_pass)) = (username.as_ref(), password.as_ref()) {
            let uname = raw_user.trim();
            let pwd = raw_pass.trim();
            if uname.is_empty() || pwd.is_empty() {
                return Err(TuliproxError::ConfigProxy("Proxy credentials missing".to_string()));
            }
            *username = Some(uname.to_string());
            *password = Some(pwd.to_string());
        } else {
            return Err(TuliproxError::ConfigProxy("Proxy credentials missing".to_string()));
        }
    }

    *url = url.trim().to_string();
    if url.is_empty() {
        return Err(TuliproxError::ConfigProxy("Proxy url missing".to_string()));
    }
    Ok(())
}

fn trim_assignment_names(names: &mut [String]) {
    for name in names.iter_mut() {
        *name = name.trim().to_string();
    }
}

impl ProxyConfigDto {
    pub fn is_empty(&self) -> bool {
        is_blank_optional_str(self.username.as_deref())
            && is_blank_optional_str(self.password.as_deref())
            && self.url.trim().is_empty()
    }

    pub fn clean(&mut self) {
        if is_blank_optional_str(self.username.as_deref()) {
            self.username = None;
        }
        if is_blank_optional_str(self.password.as_deref()) {
            self.password = None;
        }
    }

    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        prepare_proxy_fields(&mut self.url, &mut self.username, &mut self.password)
    }
}

impl NamedProxyConfigDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            return Err(TuliproxError::ConfigProxy("Proxy name missing".to_string()));
        }
        if self.name.eq_ignore_ascii_case("default") {
            return Err(TuliproxError::ConfigProxy(format!("Proxy name '{}' is reserved", self.name)));
        }
        if self.direct {
            if !is_blank_optional_string(&self.url) {
                return Err(TuliproxError::ConfigProxy(format!(
                    "Proxy '{}' is direct and must not set a url",
                    self.name
                )));
            }
            self.url = None;
            self.username = None;
            self.password = None;
        } else {
            let Some(url) = self.url.as_mut() else {
                return Err(TuliproxError::ConfigProxy(format!("Proxy '{}' requires a url", self.name)));
            };
            prepare_proxy_fields(url, &mut self.username, &mut self.password)?;
        }
        trim_assignment_names(&mut self.providers);
        trim_assignment_names(&mut self.inputs);
        trim_assignment_names(&mut self.aliases);
        Ok(())
    }
}
