use axum::http::StatusCode;

#[derive(Debug)]
pub struct ProtocolError {
    code: u16,
    reason: &'static str,
}

impl ProtocolError {
    pub fn new(code: u16, reason: &'static str) -> Self {
        Self { code, reason }
    }

    pub fn code(&self) -> u16 {
        self.code
    }

    pub fn body(&self) -> String {
        format!("{}: {}.", self.code, self.reason)
    }

    pub fn http_status(&self) -> StatusCode {
        match self.code {
            4000 => StatusCode::OK,
            4029 => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::BAD_REQUEST,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProtocolError;
    use axum::http::StatusCode;

    #[test]
    fn protocol_error_uses_original_body_and_http_mapping() {
        let error = ProtocolError::new(4010, "Wrong Channel Id");
        assert_eq!(error.body(), "4010: Wrong Channel Id.");
        assert_eq!(error.http_status(), StatusCode::BAD_REQUEST);

        assert_eq!(ProtocolError::new(4000, "OK").http_status(), StatusCode::OK);
        assert_eq!(
            ProtocolError::new(4029, "Too Many Connections").http_status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            ProtocolError::new(4999, "Other Protocol Error").http_status(),
            StatusCode::BAD_REQUEST
        );
    }
}
