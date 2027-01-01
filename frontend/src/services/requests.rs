use crate::{
    error::{Error, ErrorInfo, ErrorSetInfo},
    utils::{get_session_storage_item, remove_session_storage_item, set_session_storage_item},
};
use futures::channel::oneshot;
use gloo_net::http::{Request, RequestBuilder, Response};
use gloo_storage::{LocalStorage, Storage};
use log::{error, warn};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use shared::{
    model::JobRejectedDto,
    utils::{bin_deserialize, bin_serialize, CONTENT_TYPE_CBOR, CONTENT_TYPE_JSON, HEADER_SETUP_TOKEN},
};
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::OnceLock};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{window, FormData, ProgressEvent, XmlHttpRequest};

enum RequestMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

#[derive(Debug, Clone)]
pub struct ResponseMeta<T> {
    pub body: Option<T>,
    pub headers: HashMap<String, String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Json,
    Cbor,
    Text,
}

enum EncodedBody {
    Text(String),
    Binary(Vec<u8>),
}

impl Encoding {
    const fn as_content_type(self) -> &'static str {
        match self {
            Self::Json => CONTENT_TYPE_JSON,
            Self::Cbor => CONTENT_TYPE_CBOR,
            Self::Text => "text/plain",
        }
    }

    fn encode<B: Serialize>(self, body: &B) -> Result<EncodedBody, Error> {
        match self {
            Self::Cbor => {
                let bytes = bin_serialize(body).map_err(|_| Error::RequestError)?;
                Ok(EncodedBody::Binary(bytes))
            }
            Self::Json => {
                let text = serde_json::to_string(body).map_err(|_| Error::RequestError)?;
                Ok(EncodedBody::Text(text))
            }
            Self::Text => {
                let value = serde_json::to_value(body).map_err(|_| Error::RequestError)?;
                match value {
                    Value::String(text) => Ok(EncodedBody::Text(text)),
                    _ => Err(Error::RequestError),
                }
            }
        }
    }
}

fn apply_encoded_body(
    request: RequestBuilder,
    body: EncodedBody,
    content_type: &'static str,
) -> Result<Request, Error> {
    let request = request.header("Content-Type", content_type);
    match body {
        EncodedBody::Text(payload) => request.body(payload),
        EncodedBody::Binary(payload) => request.body(payload),
    }
    .map_err(|err| {
        error!("Failed to attach request body: {err}");
        Error::RequestError
    })
}

fn encoding_from_content_type(content_type: &str) -> Option<Encoding> {
    if content_type.contains(CONTENT_TYPE_CBOR) {
        Some(Encoding::Cbor)
    } else if content_type.contains(CONTENT_TYPE_JSON) {
        Some(Encoding::Json)
    } else if content_type.contains("text/") {
        Some(Encoding::Text)
    } else {
        None
    }
}

fn should_decode_success_body<T>(status: u16, content_type: &str) -> bool
where
    T: 'static,
{
    status != 204
        && std::any::TypeId::of::<T>() != std::any::TypeId::of::<()>()
        && encoding_from_content_type(content_type).is_some()
}

async fn decode_response_body<T>(response: Response, encoding: Encoding) -> Result<T, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
{
    match encoding {
        Encoding::Cbor => {
            let bytes = response.binary().await.map_err(|err| {
                error!("Failed to read response body for CBOR decode: {err}");
                Error::DeserializeError
            })?;
            bin_deserialize::<T>(&bytes).map_err(|err| {
                error!("Failed to deserialize {err}");
                Error::DeserializeError
            })
        }
        Encoding::Json => response.json::<T>().await.map_err(|_| Error::DeserializeError),
        Encoding::Text => match response.text().await {
            Ok(content) => serde_json::from_value::<T>(Value::String(content)).map_err(|_| Error::DeserializeError),
            Err(_) => Err(Error::RequestError),
        },
    }
}

async fn extract_error_message_checked(response: Response) -> Result<String, Error> {
    let content_type = response.headers().get("content-type").unwrap_or_default().to_ascii_lowercase();
    match encoding_from_content_type(&content_type) {
        Some(Encoding::Cbor) => {
            let bytes = response.binary().await.map_err(|_| Error::DeserializeError)?;
            let data = bin_deserialize::<ErrorInfo>(&bytes).map_err(|_| Error::DeserializeError)?;
            Ok(data.error)
        }
        Some(Encoding::Json) => {
            let data = response.json::<ErrorInfo>().await.map_err(|_| Error::DeserializeError)?;
            Ok(data.error)
        }
        _ => Ok(response.text().await.unwrap_or_default()),
    }
}

async fn extract_error_message(response: Response) -> String {
    extract_error_message_checked(response).await.unwrap_or_default()
}

/// The one status every request path turns into `Error::Unauthorized`, before any other status handling.
fn reject_unauthorized(status: u16) -> Result<(), Error> {
    if status == 401 {
        Err(Error::Unauthorized)
    } else {
        Ok(())
    }
}

fn unexpected_response_error(message: String) -> Error {
    if message.trim().is_empty() {
        Error::RequestError
    } else {
        Error::HttpResponse(message)
    }
}

/// The error of a `409`, `429` or `503` answer.
///
/// A job queue lane that refuses work answers with a [`JobRejectedDto`] (`503` when the queue
/// is closing for shutdown); that body becomes
/// [`Error::JobRejected`] so the caller can say why and when to retry. The `Retry-After`
/// header fills in the hint when the body has none. Any other body maps like every other status.
fn refusal_error(status: u16, body: &str, retry_after: Option<&str>) -> Error {
    if let Ok(mut rejected) = serde_json::from_str::<JobRejectedDto>(body) {
        if rejected.retry_after_secs.is_none() {
            rejected.retry_after_secs = retry_after.and_then(|value| value.trim().parse::<u64>().ok());
        }
        return Error::JobRejected(rejected);
    }
    let message = serde_json::from_str::<ErrorInfo>(body).map_or_else(|_| body.trim().to_string(), |info| info.error);
    status_error(status, &message).unwrap_or_else(|| unexpected_response_error(message))
}

/// Maps a non-success HTTP status onto the shared [`Error`] vocabulary.
///
/// `None` means the status carries no generic error, either because the caller decodes a
/// typed body (`422`) or because the status is not part of the protocol.
fn status_error(status: u16, message: &str) -> Option<Error> {
    let text = || {
        if message.trim().is_empty() {
            status.to_string()
        } else {
            message.to_string()
        }
    };
    match status {
        400 => Some(Error::BadRequest(text())),
        401 => Some(Error::Unauthorized),
        403 => Some(Error::Forbidden(if message.trim().is_empty() {
            "Forbidden".to_string()
        } else {
            message.to_string()
        })),
        404 => Some(Error::NotFound),
        409 => Some(Error::Conflict(if message.trim().is_empty() {
            "Configuration conflict (409)".to_string()
        } else {
            message.to_string()
        })),
        412 => Some(Error::PreconditionFailed(message.to_string())),
        428 => Some(Error::PreconditionRequired(if message.trim().is_empty() {
            "Missing precondition header (428)".to_string()
        } else {
            message.to_string()
        })),
        500 => Some(Error::InternalServerError(if message.trim().is_empty() {
            "Internal Server Error".to_string()
        } else {
            message.to_string()
        })),
        _ => None,
    }
}

const TOKEN_KEY: &str = "tuliprox.token";
const SETUP_TOKEN_KEY: &str = "tuliprox.setup_token";
/// The token of the proxy user an administrator watches as. It lives in this browser tab only and goes before the own
/// one, which stays untouched.
const PLAYER_TOKEN_KEY: &str = "tuliprox.player_token";
const LEAVE_PLAYER_KEY: &str = "tuliprox.leave_player";

thread_local! {
    static SETUP_TOKEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[idx + 1..idx + 3]) {
                    if let Ok(byte) = u8::from_str_radix(hex, 16) {
                        out.push(byte);
                        idx += 3;
                        continue;
                    }
                }
                out.push(b'%');
                idx += 1;
            }
            byte => {
                out.push(byte);
                idx += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_setup_token_from_query(search: &str) -> (Option<String>, String) {
    let raw_query = search.strip_prefix('?').unwrap_or(search);
    if raw_query.is_empty() {
        return (None, String::new());
    }
    let mut extracted: Option<String> = None;
    let mut kept = Vec::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((key, value)) = pair.split_once('=') {
            if key == "setup_token" {
                let decoded = decode_query_component(value);
                let trimmed = decoded.trim();
                if extracted.is_none() && is_valid_setup_token(trimmed) {
                    extracted = Some(trimmed.to_string());
                }
                continue;
            }
        } else if pair == "setup_token" {
            continue;
        }
        kept.push(pair);
    }
    let remaining = if kept.is_empty() { String::new() } else { format!("?{}", kept.join("&")) };
    (extracted, remaining)
}

/// The server issues URL-safe tokens; anything else is not a header value and is treated as missing.
fn is_valid_setup_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 256
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn get_setup_token() -> Option<String> {
    let cached = SETUP_TOKEN.with(|slot| slot.borrow().clone());
    if let Some(token) = cached.filter(|t| is_valid_setup_token(t)) {
        return Some(token);
    }
    let stored = get_session_storage_item(SETUP_TOKEN_KEY).filter(|t| is_valid_setup_token(t))?;
    SETUP_TOKEN.with(|slot| *slot.borrow_mut() = Some(stored.clone()));
    Some(stored)
}

pub fn set_setup_token(token: Option<&str>) {
    if let Some(token) = token.map(str::trim).filter(|t| is_valid_setup_token(t)) {
        SETUP_TOKEN.with(|slot| *slot.borrow_mut() = Some(token.to_string()));
        set_session_storage_item(SETUP_TOKEN_KEY, token);
    } else {
        SETUP_TOKEN.with(|slot| *slot.borrow_mut() = None);
        remove_session_storage_item(SETUP_TOKEN_KEY);
    }
}

pub fn clear_setup_token() { set_setup_token(None); }

/// Reads `?setup_token=` from the browser URL once, stores it in memory and sessionStorage,
/// and removes it from the address bar via `history.replaceState`.
pub fn capture_setup_token_from_url() {
    let Some(win) = window() else {
        return;
    };
    let location = win.location();
    let search = location.search().unwrap_or_default();
    let (found, remaining_query) = extract_setup_token_from_query(&search);
    if let Some(token) = found {
        set_setup_token(Some(&token));
        let pathname = location.pathname().unwrap_or_else(|_| "/".to_string());
        let hash = location.hash().unwrap_or_default();
        let clean_url = format!("{pathname}{remaining_query}{hash}");
        if let Ok(history) = win.history() {
            if let Err(err) = history.replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&clean_url)) {
                warn!("failed to remove setup_token from URL: {err:?}");
            }
        }
    } else {
        let _ = get_setup_token();
    }
}

fn attach_setup_token(mut request: RequestBuilder) -> RequestBuilder {
    if let Some(setup_token) = get_setup_token() {
        request = request.header(HEADER_SETUP_TOKEN, &setup_token);
    }
    request
}

pub fn is_playing_as_user() -> bool { get_session_storage_item(PLAYER_TOKEN_KEY).is_some() }

/// Shows the web player of the user the token belongs to.
pub fn play_as_user(token: &str) {
    set_session_storage_item(PLAYER_TOKEN_KEY, token);
    reload_page();
}

/// Goes back to the administration. The token is dropped with the next page, a running stream is still ended with it.
pub fn stop_playing_as_user() {
    set_session_storage_item(LEAVE_PLAYER_KEY, "1");
    reload_page();
}

/// Has to run before the first request of a page.
pub fn finish_playing_as_user() {
    if get_session_storage_item(LEAVE_PLAYER_KEY).is_some() {
        remove_session_storage_item(PLAYER_TOKEN_KEY);
        remove_session_storage_item(LEAVE_PLAYER_KEY);
    }
}

fn reload_page() {
    if let Some(Err(err)) = web_sys::window().map(|window| window.location().reload()) {
        warn!("failed to reload the page: {err:?}");
    }
}

pub fn get_token() -> Option<String> {
    get_session_storage_item(PLAYER_TOKEN_KEY).or_else(|| LocalStorage::get(TOKEN_KEY).ok())
}

pub fn set_token(token: Option<&str>) {
    if is_playing_as_user() {
        match token {
            Some(token) => set_session_storage_item(PLAYER_TOKEN_KEY, token),
            // Expired, or the user may no longer sign in: back to the administration, not on with its token.
            None => stop_playing_as_user(),
        }
        return;
    }
    if let Some(t) = token {
        if let Err(err) = LocalStorage::set(TOKEN_KEY, String::from(t)) {
            warn!("failed to set token in localStorage: {err:?}");
        }
    } else {
        LocalStorage::delete(TOKEN_KEY);
    }
}

const DUMMY_TOKEN: &str = "eyJraWQiOiJkZWZhdWx0IiwiYWxnIjoiUlMyNTYifQ.eyJsb2dpbiI6ImR1bW15In0.WWzZP0hICmJeIgMLVYNOpayriEC08J_lYssk9z8GglHXfZ6oJUDv3svlJDA8sQG025VA_LR5UzyyiWeQDCdpWyrCI_nI2Xd-3ga3JwWtxHE9NWFalgq0Q9jjxoB4LYWCXsAkqoZqk6s7b3F5Fi_h5oYHfwM4h8hXEbrgnJ_Z1wpSc7HNh6SUnOllxcaJOxYlRrlUn3XulSSf2NhHe3XotvFguiIV1-RIns3cSIL29bvMUEFw84w7BfJn-joynZsWlfJBvzyOiuDqduXa0deH7b962unM2wPpbvTgliJhFFOUBHClRhBOmoo0cijuMZB4K7NjgjGmU5eVfHG6pVWs_b0ikS4V_P6RJcNS6Alcc_HB_YXv0yCD3pjcBbuRXAskivEhgXuecdRMGQgohAhXplLuu5SR0K6Bcrt7UFFnBi2qN6fbw1i4s8PDXqiTu4rIg9agCkVNfplRvj8Szl6egF0Vd1TN1WGEarkdINEUyfNQkAihFY5BKxfaPun1-a0VydRMZElu6VzrrUMxXt4T7zybuJZI63C3mKLEHZixdSC76c9AE-zGom5LZYE4mqwd4dW3QHtWFZgGZiL9C_VBIf63WzjTYhWVuO2U8O9bsKkSEl5L-Ww9j8ccDHp5nc7y6yUgSYd600TBRI7WblFovLsl2tjElvUqfJZhj6JmX_Q";

// The Authorization header is for the Backend Authenticator mandatory.
// If we don't set a dummy token the backend api can't be called.
pub fn check_dummy_token() {
    if get_token().is_none() {
        set_token(Some(DUMMY_TOKEN));
    }
}

/// Builds and sends a request; the payload is attached last, after all headers are set.
async fn send_request<B>(
    method: RequestMethod,
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    request_headers: Option<&[(String, String)]>,
) -> Result<Response, Error>
where
    B: Serialize + std::fmt::Debug,
{
    let c_type = content_type.unwrap_or(Encoding::Json);
    let r_type = response_type.unwrap_or(Encoding::Json);
    // `RequestBuilder::body` consumes the builder and hands back a `Request`, which
    // no longer accepts headers. So the payload is encoded up front but only attached
    // once Authorization, the caller's extra headers and Accept have all been set.
    let (mut request, encoded) = match method {
        RequestMethod::Get => (Request::get(url), None),
        RequestMethod::Post => (Request::post(url), Some(c_type.encode(&body)?)),
        RequestMethod::Put => (Request::put(url), Some(c_type.encode(&body)?)),
        RequestMethod::Patch => (Request::patch(url), Some(c_type.encode(&body)?)),
        RequestMethod::Delete => (Request::delete(url), None),
    };
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);
    if let Some(extra_headers) = request_headers {
        for (key, value) in extra_headers {
            request = request.header(key, value);
        }
    }

    request = request.header("Accept", r_type.as_content_type());

    let sent = match encoded {
        Some(encoded) => apply_encoded_body(request, encoded, c_type.as_content_type())?.send().await,
        None => request.send().await,
    };
    sent.map_err(|e| {
        error!("{e}");
        Error::RequestError
    })
}

/// build all kinds of http request: post/get/delete etc.
async fn request<B, T>(
    method: RequestMethod,
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    request_headers: Option<&[(String, String)]>,
    response_header_keys: Option<&[&str]>,
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    let r_type = response_type.unwrap_or(Encoding::Json);
    let sent = send_request(method, url, body, content_type, response_type, request_headers).await;

    match sent {
        Ok(response) => {
            let status = response.status();
            reject_unauthorized(status)?;
            let mut response_headers = HashMap::new();
            if let Some(header_keys) = response_header_keys {
                for key in header_keys {
                    if let Some(value) = response.headers().get(key) {
                        response_headers.insert((*key).to_string(), value);
                    }
                }
            }
            match status {
                200 | 201 | 202 | 205 | 206 => {
                    let content_type = response.headers().get("content-type").unwrap_or_default().to_ascii_lowercase();
                    if !should_decode_success_body::<T>(status, &content_type) {
                        let _ = response.binary().await;
                        return Ok(ResponseMeta { body: None, headers: response_headers });
                    }
                    let decode_encoding = encoding_from_content_type(&content_type).unwrap_or(r_type);
                    let decoded = decode_response_body::<T>(response, decode_encoding).await?;
                    Ok(ResponseMeta { body: Some(decoded), headers: response_headers })
                }
                204 => Ok(ResponseMeta { body: None, headers: response_headers }),
                422 => {
                    let ct = response.headers().get("content-type").unwrap_or_default();
                    let is_json = ct.contains(CONTENT_TYPE_JSON);
                    let is_bin = !is_json && ct.contains(CONTENT_TYPE_CBOR);
                    let data: Result<ErrorSetInfo, _> = if is_bin {
                        match response.binary().await {
                            Ok(bytes) => bin_deserialize::<ErrorSetInfo>(&bytes).map_err(|_| Error::DeserializeError),
                            Err(_) => Err(Error::DeserializeError),
                        }
                    } else {
                        response.json::<ErrorSetInfo>().await.map_err(|_| Error::DeserializeError)
                    };

                    if let Ok(data) = data {
                        Err(Error::UnprocessableEntity(data))
                    } else {
                        Err(Error::DeserializeError)
                    }
                }
                409 | 429 | 503
                    if !matches!(
                        encoding_from_content_type(
                            &response.headers().get("content-type").unwrap_or_default().to_ascii_lowercase()
                        ),
                        Some(Encoding::Cbor)
                    ) =>
                {
                    let retry_after = response.headers().get("retry-after");
                    let body = response.text().await.unwrap_or_default();
                    Err(refusal_error(status, &body, retry_after.as_deref()))
                }
                _ => {
                    let message =
                        if matches!(status, 401 | 404) { String::new() } else { extract_error_message(response).await };
                    match status_error(status, &message) {
                        Some(error) => Err(error),
                        None => Err(unexpected_response_error(message)),
                    }
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Sends a JSON request and hands back status and text body for callers that handle non-success statuses
/// themselves. A 401 is not handed back: it is the same `Error::Unauthorized` every other request path reports.
async fn request_method_raw<B>(method: RequestMethod, url: &str, body: B) -> Result<RawResponse, Error>
where
    B: Serialize + std::fmt::Debug,
{
    let response = send_request(method, url, body, Some(Encoding::Json), Some(Encoding::Json), None).await?;
    let status = response.status();
    reject_unauthorized(status)?;
    let retry_after_secs = parse_retry_after(response.headers().get("retry-after").as_deref());
    let body = response.text().await.map_err(|_| Error::RequestError)?;
    Ok(RawResponse { status, body, retry_after_secs })
}

/// Put request that hands back every status with its body instead of mapping errors.
pub async fn request_put_raw<B>(url: &str, body: B) -> Result<RawResponse, Error>
where
    B: Serialize + std::fmt::Debug,
{
    request_method_raw(RequestMethod::Put, url, body).await
}

/// Post request that hands back every status with its body instead of mapping errors.
pub async fn request_post_raw<B>(url: &str, body: B) -> Result<RawResponse, Error>
where
    B: Serialize + std::fmt::Debug,
{
    request_method_raw(RequestMethod::Post, url, body).await
}

/// Delete request that hands back every status with its body instead of mapping errors.
pub async fn request_delete_raw(url: &str) -> Result<RawResponse, Error> {
    request_method_raw(RequestMethod::Delete, url, ()).await
}

/// Delete request
pub async fn request_delete<T>(
    url: &str,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
{
    request(RequestMethod::Delete, url, (), content_type, response_type, None, None).await.map(|response| response.body)
}

/// Get request
pub async fn request_get<T>(
    url: &str,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
{
    request(RequestMethod::Get, url, (), content_type, response_type, None, None).await.map(|response| response.body)
}

/// The `Retry-After` header of a `429` answer, in whole seconds.
fn parse_retry_after(value: Option<&str>) -> Option<u64> { value.and_then(|value| value.trim().parse::<u64>().ok()) }

/// A response the caller decodes itself: the status, the body text and the retry delay of a `429`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub body: String,
    pub retry_after_secs: Option<u64>,
}

/// `POST` a `multipart/form-data` body and hand back the status and the body
/// text, so the caller can read the error body of a `422`.
///
/// No `Content-Type` is set: the browser derives it from the `FormData`,
/// including the boundary the body needs. A header set here would drop it.
pub async fn request_post_form(url: &str, form: FormData) -> Result<RawResponse, Error> {
    let mut request = Request::post(url).header("Accept", CONTENT_TYPE_JSON);
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);
    let request = request.body(form).map_err(|err| {
        error!("Failed to attach the form body: {err}");
        Error::RequestError
    })?;
    let response = request.send().await.map_err(|err| {
        error!("{err}");
        Error::RequestError
    })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Ok(RawResponse { status, body, retry_after_secs: None })
}

/// `PUT` a `multipart/form-data` body; see [`request_post_form`].
pub async fn request_put_form(url: &str, form: FormData) -> Result<RawResponse, Error> {
    let mut request = Request::put(url).header("Accept", CONTENT_TYPE_JSON);
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);
    let request = request.body(form).map_err(|err| {
        error!("Failed to attach the form body: {err}");
        Error::RequestError
    })?;
    let response = request.send().await.map_err(|err| {
        error!("{err}");
        Error::RequestError
    })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    Ok(RawResponse { status, body, retry_after_secs: None })
}

struct XhrUploadGuard {
    xhr: XmlHttpRequest,
    settled: bool,
    _on_progress: Closure<dyn FnMut(ProgressEvent)>,
    _on_load: Closure<dyn FnMut()>,
    _on_error: Closure<dyn FnMut()>,
    _on_abort: Closure<dyn FnMut()>,
}

impl Drop for XhrUploadGuard {
    fn drop(&mut self) {
        if let Ok(upload) = self.xhr.upload() {
            upload.set_onprogress(None);
        }
        self.xhr.set_onload(None);
        self.xhr.set_onerror(None);
        self.xhr.set_onabort(None);
        if !self.settled {
            let _ = self.xhr.abort();
        }
    }
}

/// `POST` a `multipart/form-data` body via `XMLHttpRequest` so the caller receives
/// live upload byte progress `(loaded_bytes, total_bytes)`.
///
/// Like [`request_post_form`], `Content-Type` is intentionally omitted so the
/// browser computes the multipart boundary.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub async fn request_post_form_with_progress<F>(
    url: &str,
    form: FormData,
    extra_headers: Option<&[(String, String)]>,
    on_progress: F,
) -> Result<RawResponse, Error>
where
    F: Fn(u64, Option<u64>) + 'static,
{
    let xhr = XmlHttpRequest::new().map_err(|_| Error::RequestError)?;
    xhr.open_with_async("POST", url, true).map_err(|_| Error::RequestError)?;
    xhr.set_request_header("Accept", CONTENT_TYPE_JSON).map_err(|_| Error::RequestError)?;
    if let Some(token) = get_token() {
        xhr.set_request_header("Authorization", &format!("Bearer {token}")).map_err(|_| Error::RequestError)?;
    }
    if let Some(setup_token) = get_setup_token() {
        xhr.set_request_header(HEADER_SETUP_TOKEN, &setup_token).map_err(|_| Error::RequestError)?;
    }
    if let Some(headers) = extra_headers {
        for (key, value) in headers {
            xhr.set_request_header(key, value).map_err(|_| Error::RequestError)?;
        }
    }

    let (tx, rx) = oneshot::channel::<Result<RawResponse, Error>>();
    let sender = Rc::new(RefCell::new(Some(tx)));

    let on_upload_progress = Closure::<dyn FnMut(ProgressEvent)>::new(move |event: ProgressEvent| {
        let loaded = event.loaded().max(0.0) as u64;
        let total = (event.length_computable() && event.total() > 0.0).then_some(event.total().max(0.0) as u64);
        on_progress(loaded, total);
    });
    if let Ok(upload) = xhr.upload() {
        upload.set_onprogress(Some(on_upload_progress.as_ref().unchecked_ref()));
    }

    let on_load = {
        let xhr = xhr.clone();
        let sender = Rc::clone(&sender);
        Closure::<dyn FnMut()>::new(move || {
            if let Some(tx) = sender.borrow_mut().take() {
                let status = xhr.status().unwrap_or(0);
                let body = xhr.response_text().ok().flatten().unwrap_or_default();
                let _ = tx.send(Ok(RawResponse { status, body, retry_after_secs: None }));
            }
        })
    };
    let on_error = {
        let sender = Rc::clone(&sender);
        Closure::<dyn FnMut()>::new(move || {
            if let Some(tx) = sender.borrow_mut().take() {
                let _ = tx.send(Err(Error::RequestError));
            }
        })
    };
    let on_abort = {
        let sender = Rc::clone(&sender);
        Closure::<dyn FnMut()>::new(move || {
            if let Some(tx) = sender.borrow_mut().take() {
                let _ = tx.send(Err(Error::RequestError));
            }
        })
    };

    xhr.set_onload(Some(on_load.as_ref().unchecked_ref()));
    xhr.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    xhr.set_onabort(Some(on_abort.as_ref().unchecked_ref()));

    let mut guard = XhrUploadGuard {
        xhr,
        settled: false,
        _on_progress: on_upload_progress,
        _on_load: on_load,
        _on_error: on_error,
        _on_abort: on_abort,
    };

    if guard.xhr.send_with_opt_form_data(Some(&form)).is_err() {
        guard.settled = true;
        return Err(Error::RequestError);
    }

    let result = rx.await.unwrap_or(Err(Error::RequestError));
    guard.settled = true;
    result
}

/// Send `request` with the bearer token and an optional JSON body, and hand
/// back the status and the body text, whatever the status. For callers that
/// must read an error body the typed helpers fold away: a `422` with field
/// problems, or the exact status a plugin frame is told.
pub async fn request_raw(request: RequestBuilder, json_body: Option<String>) -> Result<RawResponse, Error> {
    let mut request = request.header("Accept", CONTENT_TYPE_JSON);
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);
    let response = match json_body {
        Some(payload) => {
            request
                .header("Content-Type", CONTENT_TYPE_JSON)
                .body(payload)
                .map_err(|_| Error::RequestError)?
                .send()
                .await
        }
        None => request.send().await,
    }
    .map_err(|err| {
        error!("{err}");
        Error::RequestError
    })?;
    let retry_after_secs = parse_retry_after(response.headers().get("retry-after").as_deref());
    let status = response.status();
    Ok(RawResponse { status, body: response.text().await.unwrap_or_default(), retry_after_secs })
}

pub async fn request_get_binary(url: &str, if_match: Option<&str>) -> Result<Vec<u8>, Error> {
    let mut request = Request::get(url);
    if let Some(revision) = if_match {
        request = request.header("If-Match", revision);
    }
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);

    let response = request.send().await.map_err(|err| {
        error!("{err}");
        Error::RequestError
    })?;

    reject_unauthorized(response.status())?;
    let status = response.status();
    match status {
        200 | 205 | 206 => response.binary().await.map_err(|err| {
            error!("Failed to read binary response body: {err}");
            Error::RequestError
        }),
        _ => {
            let message =
                if matches!(status, 401 | 404) { String::new() } else { extract_error_message(response).await };
            match status_error(status, &message) {
                Some(error) => Err(error),
                None => Err(unexpected_response_error(message)),
            }
        }
    }
}

pub async fn request_get_meta<T>(
    url: &str,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    response_header_keys: &[&str],
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
{
    request(RequestMethod::Get, url, (), content_type, response_type, None, Some(response_header_keys)).await
}

// pub async fn request_get_api<T>(url: &str) -> Result<T, Error>
// where
//     T: DeserializeOwned + 'static + std::fmt::Debug,
// {
//     request(RequestMethod::Get, format!("{API_ROOT}{url}").as_str(), ()).await
// }

/// Post request with a body
pub async fn request_post<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Post, url, body, content_type, response_type, None, None).await.map(|response| response.body)
}

pub async fn request_post_meta<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    request_headers: Option<&[(String, String)]>,
    response_header_keys: &[&str],
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Post, url, body, content_type, response_type, request_headers, Some(response_header_keys))
        .await
}

/// A failed write request whose failure body is decoded by the caller.
///
/// Endpoints that answer a failure with a typed body (409 conflict, 422 field errors) cannot
/// use [`request`], which maps every non-success status onto [`Error`] and drops the body.
/// This keeps the auth header, the dummy token and the status mapping in one place while
/// leaving the body to the caller.
#[derive(Debug)]
pub struct WriteFailure<E> {
    /// `0` when the request never reached the server.
    pub status: u16,
    /// Shared error mapping for the status, `None` for statuses decoded by the caller.
    pub error: Option<Error>,
    /// Decoded failure body, when the payload could be deserialized into `E`.
    pub body: Option<E>,
    /// Human readable failure text (the decoded `error` field when the body carried one).
    pub message: String,
}

impl<E> WriteFailure<E> {
    fn transport(error: Error) -> Self { Self { status: 0, error: Some(error), body: None, message: String::new() } }

    /// Error text for callers that cannot use the typed body.
    #[must_use]
    pub fn into_message(self) -> String { self.error.map_or(self.message, |error| error.to_string()) }
}

/// JSON `POST` whose failure body is deserialized into `E` instead of being folded into a string.
pub async fn request_post_with_error_body<B, T, E>(url: &str, body: B) -> Result<Option<T>, WriteFailure<E>>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
    E: DeserializeOwned,
{
    check_dummy_token();

    let encoded = Encoding::Json.encode(&body).map_err(WriteFailure::transport)?;
    let mut request = Request::post(url);
    if let Some(token) = get_token() {
        request = request.header("Authorization", format!("Bearer {token}").as_str());
    }
    request = attach_setup_token(request);
    request = request.header("Accept", Encoding::Json.as_content_type());
    let request =
        apply_encoded_body(request, encoded, Encoding::Json.as_content_type()).map_err(WriteFailure::transport)?;

    let response = request.send().await.map_err(|err| {
        error!("{err}");
        WriteFailure::transport(Error::RequestError)
    })?;

    let status = response.status();
    if (200..300).contains(&status) {
        let content_type = response.headers().get("content-type").unwrap_or_default().to_ascii_lowercase();
        if !should_decode_success_body::<T>(status, &content_type) {
            let _ = response.binary().await;
            return Ok(None);
        }
        let encoding = encoding_from_content_type(&content_type).unwrap_or(Encoding::Json);
        return decode_response_body::<T>(response, encoding).await.map(Some).map_err(WriteFailure::transport);
    }

    let bytes = response.binary().await.unwrap_or_default();
    let message = serde_json::from_slice::<ErrorInfo>(&bytes)
        .map_or_else(|_| String::from_utf8_lossy(&bytes).trim().to_string(), |info| info.error);
    let body = serde_json::from_slice::<E>(&bytes).ok();
    Err(WriteFailure { status, error: status_error(status, &message), body, message })
}

/// Put request with a body
pub async fn request_put<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Put, url, body, content_type, response_type, None, None).await.map(|response| response.body)
}

pub async fn request_put_meta<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    request_headers: Option<&[(String, String)]>,
    response_header_keys: &[&str],
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Put, url, body, content_type, response_type, request_headers, Some(response_header_keys))
        .await
}

/// Patch request with a body
pub async fn request_patch<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Patch, url, body, content_type, response_type, None, None)
        .await
        .map(|response| response.body)
}

pub async fn request_patch_meta<B, T>(
    url: &str,
    body: B,
    content_type: Option<Encoding>,
    response_type: Option<Encoding>,
    request_headers: Option<&[(String, String)]>,
    response_header_keys: &[&str],
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
    B: Serialize + std::fmt::Debug,
{
    request(RequestMethod::Patch, url, body, content_type, response_type, request_headers, Some(response_header_keys))
        .await
}

/// Set limit for pagination
pub fn limit(count: u32, p: u32) -> String {
    let offset = if p > 0 { p * count } else { 0 };
    format!("limit={count}&offset={offset}")
}

static BASE_HREF: OnceLock<String> = OnceLock::new();

pub fn get_base_href() -> String {
    BASE_HREF
        .get_or_init(|| {
            let mut href = window()
                .and_then(|w| w.document())
                .and_then(|doc| doc.query_selector("base").ok().flatten())
                .and_then(|base| base.get_attribute("href"))
                .map_or_else(|| "/".to_owned(), |s| s.trim().to_owned());

            if !href.ends_with('/') {
                href.push('/');
            }

            href
        })
        .clone()
}

pub async fn request_delete_meta<T>(
    url: &str,
    request_headers: &[(String, String)],
    response_header_keys: &[&str],
) -> Result<ResponseMeta<T>, Error>
where
    T: DeserializeOwned + 'static + std::fmt::Debug,
{
    request(RequestMethod::Delete, url, (), None, None, Some(request_headers), Some(response_header_keys)).await
}

#[cfg(test)]
mod tests {
    use super::{
        parse_retry_after, refusal_error, reject_unauthorized, should_decode_success_body, unexpected_response_error,
    };
    use crate::error::Error;
    use shared::model::{JobRejectReason, JobRejectedDto};

    fn rejected(retry_after_secs: Option<u64>) -> JobRejectedDto {
        JobRejectedDto {
            error: "queue full".to_string(),
            reason: JobRejectReason::QueueFull,
            lane: "playlist_update".to_string(),
            queued: 16,
            queue_size: 16,
            retry_after_secs,
        }
    }

    #[test]
    fn a_job_rejection_body_becomes_a_typed_error() {
        let body = serde_json::to_string(&rejected(Some(30))).unwrap();
        assert_eq!(refusal_error(409, &body, Some("99")), Error::JobRejected(rejected(Some(30))));
    }

    #[test]
    fn the_retry_after_header_fills_a_missing_hint() {
        let body = serde_json::to_string(&rejected(None)).unwrap();
        assert_eq!(refusal_error(429, &body, Some(" 12 ")), Error::JobRejected(rejected(Some(12))));
        assert_eq!(refusal_error(429, &body, Some("soon")), Error::JobRejected(rejected(None)));
    }

    #[test]
    fn other_refusals_keep_their_usual_mapping() {
        assert_eq!(refusal_error(409, r#"{"error":"busy"}"#, None), Error::Conflict("busy".to_string()));
        assert_eq!(refusal_error(409, "", None), Error::Conflict("Configuration conflict (409)".to_string()));
        assert_eq!(refusal_error(429, r#"{"error":"slow down"}"#, None), Error::HttpResponse("slow down".to_string()));
    }

    #[test]
    fn a_closing_queue_answers_503_with_a_typed_rejection() {
        let closed = JobRejectedDto {
            error: "job queue is closed".to_string(),
            reason: JobRejectReason::Closed,
            lane: "playlist_update".to_string(),
            queued: 0,
            queue_size: 16,
            retry_after_secs: None,
        };
        let body = serde_json::to_string(&closed).unwrap();
        assert_eq!(refusal_error(503, &body, None), Error::JobRejected(closed));
    }

    #[test]
    fn other_503_answers_keep_their_usual_mapping() {
        assert_eq!(
            refusal_error(503, r#"{"error":"maintenance"}"#, None),
            Error::HttpResponse("maintenance".to_string())
        );
        assert_eq!(
            refusal_error(503, " Service Unavailable ", None),
            Error::HttpResponse("Service Unavailable".to_string())
        );
        assert_eq!(refusal_error(503, "", None), Error::RequestError);
    }

    #[test]
    fn the_retry_after_header_parses_whole_seconds_only() {
        assert_eq!(parse_retry_after(Some("60")), Some(60));
        assert_eq!(parse_retry_after(Some(" 0 ")), Some(0));
        assert_eq!(parse_retry_after(Some("soon")), None);
        assert_eq!(parse_retry_after(Some("-1")), None);
        assert_eq!(parse_retry_after(None), None);
    }

    #[test]
    fn accepted_json_response_with_body_is_decoded() {
        assert!(should_decode_success_body::<serde_json::Value>(202, "application/json"));
    }

    #[test]
    fn accepted_response_without_decodable_content_type_is_not_decoded() {
        assert!(!should_decode_success_body::<serde_json::Value>(202, ""));
    }

    #[test]
    fn no_content_and_unit_responses_are_not_decoded() {
        assert!(!should_decode_success_body::<serde_json::Value>(204, "application/json"));
        assert!(!should_decode_success_body::<()>(202, "application/json"));
    }

    #[test]
    fn only_401_is_rejected_as_unauthorized() {
        assert_eq!(reject_unauthorized(401), Err(Error::Unauthorized));
        for status in [200, 204, 400, 403, 404, 409, 422, 423, 500] {
            assert_eq!(reject_unauthorized(status), Ok(()));
        }
    }

    #[test]
    fn unexpected_http_status_preserves_recording_error_code() {
        assert_eq!(
            unexpected_response_error("recording_disabled".to_string()),
            Error::HttpResponse("recording_disabled".to_string())
        );
    }

    #[test]
    fn setup_token_is_extracted_and_stripped_from_query_string() {
        assert_eq!(
            super::extract_setup_token_from_query("?setup_token=abc123"),
            (Some("abc123".to_string()), String::new())
        );
        assert_eq!(
            super::extract_setup_token_from_query("?foo=1&setup_token=tok_1-a&bar=2"),
            (Some("tok_1-a".to_string()), "?foo=1&bar=2".to_string())
        );
        // A value that is not a valid header value is dropped but still removed from the URL.
        assert_eq!(super::extract_setup_token_from_query("?setup_token=abc%0Adef&foo=1"), (None, "?foo=1".to_string()));
        assert_eq!(super::extract_setup_token_from_query("?setup_token=tok%201"), (None, String::new()));
        assert_eq!(super::extract_setup_token_from_query("?foo=1&bar=2"), (None, "?foo=1&bar=2".to_string()));
        assert_eq!(super::extract_setup_token_from_query(""), (None, String::new()));
    }
}
