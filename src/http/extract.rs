//! Extractors that turn rejections into problem+json responses.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;

use super::error::ApiError;

/// JSON request body. Rejections become `400 invalid_request`,
/// `413 payload_too_large` or (a stalled body) `408 request_timeout`.
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(v) = Json::<T>::from_request(req, state).await?;
        Ok(ApiJson(v))
    }
}

/// Optional JSON request body: an empty body or `null` yields `T::default()`.
pub struct OptionalJson<T>(pub T);

impl<T, S> FromRequest<S> for OptionalJson<T>
where
    T: DeserializeOwned + Default,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state).await.map_err(|e| {
            let status = e.status();
            ApiError::body_rejection(e, status, |e| e.body_text())
        })?;
        // An empty body and a JSON `null` (what generated clients send for an
        // omitted optional body) both mean "no body".
        if bytes.iter().all(u8::is_ascii_whitespace) || bytes.trim_ascii() == b"null" {
            return Ok(OptionalJson(T::default()));
        }
        serde_json::from_slice(&bytes)
            .map(OptionalJson)
            .map_err(|e| {
                ApiError::invalid(format!("failed to parse the request body as JSON: {e}"))
            })
    }
}

/// Query string parameters.
pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(v) = Query::<T>::from_request_parts(parts, state).await?;
        Ok(ApiQuery(v))
    }
}

/// Path parameters.
pub struct ApiPath<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiPath<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path(v) = Path::<T>::from_request_parts(parts, state).await?;
        Ok(ApiPath(v))
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse as _;
    use hyper::body::{Body as HttpBody, Frame};
    use tower_http::timeout::TimeoutBody;

    use super::*;
    use crate::model::ErrorCode;

    /// A body that sends its first bytes, then stalls forever.
    struct Stalls(Option<Bytes>);

    impl HttpBody for Stalls {
        type Data = Bytes;
        type Error = std::convert::Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            match self.0.take() {
                Some(data) => Poll::Ready(Some(Ok(Frame::data(data)))),
                None => Poll::Pending,
            }
        }
    }

    fn stalled_request() -> Request {
        let body = TimeoutBody::new(
            Duration::from_millis(20),
            Stalls(Some(Bytes::from_static(b"{\"work"))),
        );
        Request::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::new(body))
            .expect("request")
    }

    fn assert_timeout(err: ApiError) {
        assert_eq!(err.status, StatusCode::REQUEST_TIMEOUT, "{}", err.detail);
        assert_eq!(err.code, ErrorCode::RequestTimeout);
        // Not the message of --body-deadline.
        assert_eq!(
            err.detail,
            "the request body stopped arriving before it was complete"
        );
        let response = err.into_response();
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }

    #[tokio::test]
    async fn a_stalled_body_is_a_timeout_not_an_invalid_request() {
        let Err(err) = ApiJson::<serde_json::Value>::from_request(stalled_request(), &()).await
        else {
            panic!("accepted a stalled body");
        };
        assert_timeout(err);
        let Err(err) =
            OptionalJson::<Option<serde_json::Value>>::from_request(stalled_request(), &()).await
        else {
            panic!("accepted a stalled body");
        };
        assert_timeout(err);
    }
}
