//! A rewritten catalogue image names a slot on one published edition. The URL and input headers are
//! resolved together when the viewer opens it; ordinary EPG URL tokens never identify an input.
use super::MAX_XMLTV_RESOURCE_TOKEN_LEN;
use crate::{
    api::{
        api_utils::{resource_input_for_url, resource_response, ResourceFetchPolicy},
        model::AppState,
    },
    model::{ConfigTarget, ProxyUserCredentials},
    repository::XtreamUserItemLookup,
    utils::{deobscure_authenticated_bytes, obscure_authenticated_bytes},
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use shared::model::{InputFetchMethod, VirtualId, XtreamArtwork, XtreamCluster, XtreamMappingOptions};
use std::{borrow::Cow, sync::Arc};
use url::Url;

// The dot cannot occur in a legacy base64url token. Removing the prefix cannot change a token's domain.
pub(super) const PREFIX: &str = "art.";
const DOMAIN: &[u8] = b"tuliprox.xmltv.catalogue-artwork.v1";

#[derive(Serialize, Deserialize)]
struct ArtworkRef<'a> {
    target: Cow<'a, str>,
    viewer: Cow<'a, str>,
    edition: VirtualId,
    field: Cow<'a, str>,
}

pub(super) struct CatalogueIcons {
    pub(super) target: String,
    pub(super) mapping: XtreamMappingOptions,
}

impl CatalogueIcons {
    pub(super) fn token(&self, artwork: &XtreamArtwork) -> Option<String> {
        let (edition, field) = artwork.resource_slot();
        let reference = ArtworkRef {
            target: Cow::Borrowed(&self.target),
            viewer: Cow::Borrowed(&self.mapping.username),
            edition,
            field,
        };
        let bytes = serde_json::to_vec(&reference).ok()?;
        let token = obscure_authenticated_bytes(&self.mapping.encrypt_secret, DOMAIN, &bytes).ok()?;
        (PREFIX.len() + token.len() <= MAX_XMLTV_RESOURCE_TOKEN_LEN).then(|| format!("{PREFIX}{token}"))
    }
}

pub(super) async fn serve(
    app: &Arc<AppState>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    headers: &HeaderMap,
    token: &str,
) -> Response {
    if token.len() > MAX_XMLTV_RESOURCE_TOKEN_LEN - PREFIX.len() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(bytes) = deobscure_authenticated_bytes(&app.get_encrypt_secret(), DOMAIN, token) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(image) = serde_json::from_slice::<ArtworkRef>(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if image.target != target.name || image.viewer != user.username || target.get_xtream_output().is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let lookup =
        XtreamUserItemLookup::new(&app.app_config, &app.playlists, target, user, &[XtreamCluster::Video]).await;
    let Some(movie) =
        lookup.get(image.edition.get(), XtreamCluster::Video).await.filter(|item| item.item_type.is_video())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(url) = movie.resolve_resource_url(&image.field) else { return StatusCode::NOT_FOUND.into_response() };
    if !Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let sources = app.app_config.vod_catalogue_sources(&target.name);
    let Some(owner) = sources.owner_of(&movie.input_name) else { return StatusCode::NOT_FOUND.into_response() };
    let mut account = match owner.alias_by_name(&movie.input_name) {
        Some(alias) => Cow::Owned(owner.as_input(alias)),
        None => Cow::Borrowed(owner.as_ref()),
    };
    // The input's playlist may use POST; opening an image is always a GET.
    if account.method != InputFetchMethod::GET {
        account.to_mut().method = InputFetchMethod::GET;
    }
    let input = resource_input_for_url(Some(&account), &url);
    resource_response(app, ResourceFetchPolicy::NonPublic, &url, headers, input).await.into_response()
}
