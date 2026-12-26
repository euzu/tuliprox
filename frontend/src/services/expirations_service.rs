use crate::{
    error::Error,
    services::{get_base_href, request_get},
};
use shared::{model::ExpirationsDto, utils::concat_path_leading_slash};

pub struct ExpirationsService {
    path: String,
}

impl Default for ExpirationsService {
    fn default() -> Self { Self::new() }
}

impl ExpirationsService {
    pub fn new() -> Self { Self { path: concat_path_leading_slash(&get_base_href(), "api/v1/expirations") } }

    pub async fn get(&self) -> Result<ExpirationsDto, Error> {
        request_get(&self.path, None, None).await?.ok_or(Error::DeserializeError)
    }
}
