use base64::Engine;
use lettre::{
    message::{header::ContentType, Mailbox, MultiPart, SinglePart},
    transport::smtp::{
        authentication::{Credentials, Mechanism},
        client::{Tls, TlsParameters},
    },
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum SmtpError {
    #[error("build error: {0}")]
    Build(String),
    #[error("send error: {0}")]
    Send(String),
    #[error("attachment decode error: {0}")]
    Attachment(String),
}

#[derive(Clone)]
pub struct AttachmentData {
    pub filename: String,
    pub content_type: String,
    pub data: String, // base64-encoded
}

#[derive(Clone)]
pub struct SendRequest {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub pgp_mime_mode: Option<String>,
    pub pgp_signature: Option<String>,
    pub calendar_method: Option<String>,
    pub calendar_ics: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub attachments: Vec<AttachmentData>,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_user: String,
    pub smtp_pass: String,
    pub oauth_token: Option<String>,
    pub auth_scheme: String,
    /// User-approved TLS trust exception (DER certificate). Added as a trust
    /// anchor with hostname verification disabled; `None` keeps strict WebPKI
    /// verification.
    pub trusted_cert_der: Option<Vec<u8>>,
}

/// Send an email and return (Message-ID, raw bytes for IMAP APPEND).
///
/// An OAuth account normally authenticates with XOAUTH2. If the server does
/// not advertise that mechanism and the account also has a stored password,
/// delivery is retried with password authentication instead.
pub async fn send(req: SendRequest) -> Result<(String, Vec<u8>), SmtpError> {
    match deliver_with_auth(&req).await {
        Err(error) if xoauth2_unavailable(&req, &error) => {
            if req.smtp_pass.is_empty() {
                Err(xoauth2_unsupported_error())
            } else {
                deliver_with_auth(&password_fallback(&req)).await
            }
        }
        result => result,
    }
}

async fn deliver_with_auth(req: &SendRequest) -> Result<(String, Vec<u8>), SmtpError> {
    let message = build_message(req)?;
    let raw = message.formatted();

    let message_id = message
        .headers()
        .get_raw("Message-ID")
        .unwrap_or("")
        .trim()
        .to_owned();

    let transport = build_transport(req)?;
    transport
        .send(message)
        .await
        .map_err(|e| SmtpError::Send(e.to_string()))?;

    Ok((message_id, raw))
}

/// Build the message without sending and return (Message-ID, raw bytes) —
/// used when delivery happens through a provider API instead of SMTP.
pub fn build_raw_with_id(req: &SendRequest) -> Result<(String, Vec<u8>), SmtpError> {
    let message = build_message(req)?;
    let raw = message.formatted();
    let message_id = message
        .headers()
        .get_raw("Message-ID")
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok((message_id, raw))
}

/// Test SMTP connectivity and authentication without sending a message.
///
/// Connects, performs the TLS handshake, EHLO and AUTH, then closes. OAuth
/// accounts use XOAUTH2 only when the server advertises it; otherwise a
/// stored password is used when one exists. Used by the settings connection
/// check so a broken outgoing path is visible before a send fails.
#[allow(clippy::too_many_arguments)]
pub async fn test_connection(
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
    oauth_token: Option<&str>,
    auth_scheme: &str,
    trusted_cert_der: Option<&[u8]>,
) -> Result<(), SmtpError> {
    let request = SendRequest {
        from: String::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: String::new(),
        body_text: None,
        body_html: None,
        pgp_mime_mode: None,
        pgp_signature: None,
        calendar_method: None,
        calendar_ics: None,
        in_reply_to: None,
        references: None,
        attachments: Vec::new(),
        smtp_host: host.to_owned(),
        smtp_port: port,
        smtp_user: user.to_owned(),
        smtp_pass: pass.to_owned(),
        oauth_token: oauth_token.map(str::to_owned),
        auth_scheme: auth_scheme.to_owned(),
        trusted_cert_der: trusted_cert_der.map(<[u8]>::to_vec),
    };
    match run_test(&request).await {
        Err(error) if xoauth2_unavailable(&request, &error) => {
            if request.smtp_pass.is_empty() {
                Err(xoauth2_unsupported_error())
            } else {
                run_test(&password_fallback(&request)).await
            }
        }
        result => result,
    }
}

async fn run_test(request: &SendRequest) -> Result<(), SmtpError> {
    let transport = build_transport(request)?;
    let connected = transport
        .test_connection()
        .await
        .map_err(|e| SmtpError::Send(e.to_string()))?;
    if connected {
        Ok(())
    } else {
        Err(SmtpError::Send(
            "SMTP server did not confirm the connection".into(),
        ))
    }
}

/// Whether the server refused XOAUTH2 because it does not advertise the
/// mechanism. lettre checks the EHLO `AUTH` list before sending any
/// credentials and reports this exact failure when none of the offered
/// mechanisms is available.
fn xoauth2_unavailable(request: &SendRequest, error: &SmtpError) -> bool {
    request.auth_scheme == "xoauth2"
        && error
            .to_string()
            .contains("No compatible authentication mechanism")
}

fn xoauth2_unsupported_error() -> SmtpError {
    SmtpError::Build("SMTP server does not offer XOAUTH2 authentication".into())
}

/// Same request with password authentication, for a server that does not
/// advertise XOAUTH2 on an account that still has a stored password.
fn password_fallback(request: &SendRequest) -> SendRequest {
    let mut fallback = request.clone();
    fallback.auth_scheme = "plain".to_owned();
    fallback.oauth_token = None;
    fallback
}

fn build_message(req: &SendRequest) -> Result<Message, SmtpError> {
    let from: Mailbox = req
        .from
        .parse()
        .map_err(|e: lettre::address::AddressError| SmtpError::Build(e.to_string()))?;
    let mut builder = Message::builder().from(from).subject(&req.subject);

    for addr in &req.to {
        let mb: Mailbox = addr
            .parse()
            .map_err(|e: lettre::address::AddressError| SmtpError::Build(e.to_string()))?;
        builder = builder.to(mb);
    }
    for addr in &req.cc {
        let mb: Mailbox = addr
            .parse()
            .map_err(|e: lettre::address::AddressError| SmtpError::Build(e.to_string()))?;
        builder = builder.cc(mb);
    }
    for addr in &req.bcc {
        let mb: Mailbox = addr
            .parse()
            .map_err(|e: lettre::address::AddressError| SmtpError::Build(e.to_string()))?;
        builder = builder.bcc(mb);
    }

    if let Some(ref irt) = req.in_reply_to {
        builder = builder.in_reply_to(irt.clone());
    }
    if let Some(ref refs) = req.references {
        builder = builder.references(refs.clone());
    }

    if let Some(mode) = req.pgp_mime_mode.as_deref() {
        return match mode {
            "encrypted" => {
                let encrypted = req.body_text.clone().unwrap_or_default();
                builder
                    .multipart(
                        MultiPart::encrypted("application/pgp-encrypted".to_owned())
                            .singlepart(
                                SinglePart::builder()
                                    .header(ContentType::parse("application/pgp-encrypted").unwrap())
                                    .body(String::from("Version: 1")),
                            )
                            .singlepart(
                                SinglePart::builder()
                                    .header(
                                        ContentType::parse("application/octet-stream; name=\"encrypted.asc\"")
                                            .unwrap(),
                                    )
                                    .header(lettre::message::header::ContentDisposition::inline_with_name(
                                        "encrypted.asc",
                                    ))
                                    .body(encrypted),
                            ),
                    )
                    .map_err(|e| SmtpError::Build(e.to_string()))
            }
            "signed" => {
                let text = req.body_text.clone().unwrap_or_default();
                let signature = req.pgp_signature.clone().ok_or_else(|| {
                    SmtpError::Build("pgp_signature required for multipart/signed".into())
                })?;
                builder
                    .multipart(
                        MultiPart::signed(
                            "application/pgp-signature".to_owned(),
                            "pgp-sha256".to_owned(),
                        )
                        .singlepart(SinglePart::plain(text))
                        .singlepart(
                            SinglePart::builder()
                                .header(
                                    ContentType::parse(
                                        "application/pgp-signature; name=\"signature.asc\"",
                                    )
                                    .unwrap(),
                                )
                                .header(lettre::message::header::ContentDisposition::attachment(
                                    "signature.asc",
                                ))
                                .body(signature),
                        ),
                    )
                    .map_err(|e| SmtpError::Build(e.to_string()))
            }
            other => Err(SmtpError::Build(format!(
                "unsupported PGP/MIME mode: {other}"
            ))),
        };
    }

    if let Some(calendar_ics) = req.calendar_ics.as_ref() {
        let method = req
            .calendar_method
            .as_deref()
            .unwrap_or("PUBLISH")
            .to_ascii_uppercase();
        let text = req.body_text.clone().unwrap_or_default();
        let calendar_part = SinglePart::builder()
            .header(
                ContentType::parse(&format!("text/calendar; method={method}; charset=utf-8"))
                    .unwrap_or(ContentType::TEXT_PLAIN),
            )
            .body(calendar_ics.clone());
        let alternative = MultiPart::alternative()
            .singlepart(SinglePart::plain(text))
            .singlepart(calendar_part);

        if req.attachments.is_empty() {
            return builder
                .multipart(alternative)
                .map_err(|e| SmtpError::Build(e.to_string()));
        }

        let mut mixed = MultiPart::mixed().multipart(alternative);
        for att in &req.attachments {
            let data = base64::engine::general_purpose::STANDARD
                .decode(&att.data)
                .map_err(|e| SmtpError::Attachment(e.to_string()))?;
            let ct: ContentType = att.content_type.parse().unwrap_or(ContentType::TEXT_PLAIN);
            mixed = mixed
                .singlepart(lettre::message::Attachment::new(att.filename.clone()).body(data, ct));
        }

        return builder
            .multipart(mixed)
            .map_err(|e| SmtpError::Build(e.to_string()));
    }

    // No attachments: simple body
    if req.attachments.is_empty() {
        return match (&req.body_text, &req.body_html) {
            (Some(text), Some(html)) => builder
                .multipart(
                    MultiPart::alternative()
                        .singlepart(SinglePart::plain(text.clone()))
                        .singlepart(SinglePart::html(html.clone())),
                )
                .map_err(|e| SmtpError::Build(e.to_string())),
            (Some(text), None) => builder
                .body(text.clone())
                .map_err(|e| SmtpError::Build(e.to_string())),
            (None, Some(html)) => builder
                .singlepart(SinglePart::html(html.clone()))
                .map_err(|e| SmtpError::Build(e.to_string())),
            (None, None) => builder
                .body(String::new())
                .map_err(|e| SmtpError::Build(e.to_string())),
        };
    }

    // With attachments
    let body_part = match (&req.body_text, &req.body_html) {
        (Some(text), Some(html)) => MultiPart::alternative()
            .singlepart(SinglePart::plain(text.clone()))
            .singlepart(SinglePart::html(html.clone())),
        (Some(text), None) => MultiPart::mixed().singlepart(SinglePart::plain(text.clone())),
        (None, Some(html)) => MultiPart::mixed().singlepart(SinglePart::html(html.clone())),
        (None, None) => MultiPart::mixed().singlepart(SinglePart::plain(String::new())),
    };

    let mut mixed = MultiPart::mixed().multipart(body_part);
    for att in &req.attachments {
        let data = base64::engine::general_purpose::STANDARD
            .decode(&att.data)
            .map_err(|e| SmtpError::Attachment(e.to_string()))?;
        let ct: ContentType = att.content_type.parse().unwrap_or(ContentType::TEXT_PLAIN);
        mixed =
            mixed.singlepart(lettre::message::Attachment::new(att.filename.clone()).body(data, ct));
    }

    builder
        .multipart(mixed)
        .map_err(|e| SmtpError::Build(e.to_string()))
}

fn build_transport(req: &SendRequest) -> Result<AsyncSmtpTransport<Tokio1Executor>, SmtpError> {
    let mut tls_builder = TlsParameters::builder(req.smtp_host.clone());
    if let Some(der) = &req.trusted_cert_der {
        let cert = lettre::transport::smtp::client::Certificate::from_der(der.clone())
            .map_err(|e| SmtpError::Build(format!("trusted certificate invalid: {e}")))?;
        tls_builder = tls_builder
            .add_root_certificate(cert)
            .dangerous_accept_invalid_hostnames(true);
    }
    let tls_params = tls_builder
        .build()
        .map_err(|e| SmtpError::Build(e.to_string()))?;

    let tls = if uses_implicit_tls(req.smtp_port) {
        Tls::Wrapper(tls_params)
    } else {
        Tls::Required(tls_params)
    };
    let mut transport_builder = AsyncSmtpTransport::<Tokio1Executor>::relay(&req.smtp_host)
        .map_err(|e| SmtpError::Build(e.to_string()))?
        .port(req.smtp_port)
        .tls(tls)
        .timeout(Some(Duration::from_secs(30)));

    let (credentials, mechanisms) = auth_for(
        &req.auth_scheme,
        &req.smtp_user,
        &req.smtp_pass,
        req.oauth_token.as_deref(),
    );
    transport_builder = transport_builder.credentials(credentials);
    if let Some(mechanisms) = mechanisms {
        transport_builder = transport_builder.authentication(mechanisms);
    }

    Ok(transport_builder.build())
}

/// Credentials and, for XOAUTH2, the mechanism to use for an SMTP connection.
///
/// XOAUTH2 passes the raw access token: lettre builds the
/// `user=…\x01auth=Bearer …\x01\x01` payload and base64-encodes it. Passing an
/// already encoded payload as a password makes lettre send AUTH PLAIN, which
/// Gmail rejects with 535 "Username and Password not accepted".
fn auth_for(
    auth_scheme: &str,
    smtp_user: &str,
    smtp_pass: &str,
    oauth_token: Option<&str>,
) -> (Credentials, Option<Vec<Mechanism>>) {
    if auth_scheme == "xoauth2" {
        (
            Credentials::new(
                smtp_user.to_owned(),
                oauth_token.unwrap_or_default().to_owned(),
            ),
            Some(vec![Mechanism::Xoauth2]),
        )
    } else {
        (
            Credentials::new(smtp_user.to_owned(), smtp_pass.to_owned()),
            None,
        )
    }
}

fn uses_implicit_tls(port: u16) -> bool {
    port == 465
}

#[cfg(test)]
mod tests {
    use super::{
        auth_for, password_fallback, uses_implicit_tls, xoauth2_unavailable, Mechanism,
        SendRequest, SmtpError,
    };

    fn base_request() -> SendRequest {
        SendRequest {
            from: "sender@example.com".to_owned(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: String::new(),
            body_text: None,
            body_html: None,
            pgp_mime_mode: None,
            pgp_signature: None,
            calendar_method: None,
            calendar_ics: None,
            in_reply_to: None,
            references: None,
            attachments: Vec::new(),
            smtp_host: "smtp.example.com".to_owned(),
            smtp_port: 587,
            smtp_user: "user@example.com".to_owned(),
            smtp_pass: String::new(),
            oauth_token: None,
            auth_scheme: "plain".to_owned(),
            trusted_cert_der: None,
        }
    }

    #[test]
    fn smtp_465_uses_implicit_tls() {
        assert!(uses_implicit_tls(465));
        assert!(!uses_implicit_tls(587));
    }

    #[test]
    fn xoauth2_uses_the_raw_token_and_native_mechanism() {
        let (credentials, mechanisms) =
            auth_for("xoauth2", "user@example.com", "", Some("ya29.token"));

        assert_eq!(mechanisms, Some(vec![Mechanism::Xoauth2]));
        assert_eq!(
            Mechanism::Xoauth2.response(&credentials, None).unwrap(),
            "user=user@example.com\x01auth=Bearer ya29.token\x01\x01"
        );
    }

    #[test]
    fn password_accounts_keep_the_default_mechanisms() {
        let (_, mechanisms) = auth_for("plain", "user@example.com", "secret", None);
        assert_eq!(mechanisms, None);
    }

    #[test]
    fn an_unadvertised_xoauth2_mechanism_falls_back_to_a_stored_password() {
        let mut request = base_request();
        request.auth_scheme = "xoauth2".to_owned();
        request.oauth_token = Some("ya29.token".to_owned());
        request.smtp_pass = "app-password".to_owned();

        let unsupported = SmtpError::Send(
            "client error: No compatible authentication mechanism was found".to_owned(),
        );
        assert!(xoauth2_unavailable(&request, &unsupported));

        let fallback = password_fallback(&request);
        assert_eq!(fallback.auth_scheme, "plain");
        assert_eq!(fallback.oauth_token, None);
        assert_eq!(fallback.smtp_pass, "app-password");
    }

    #[test]
    fn rejected_xoauth2_credentials_do_not_fall_back_to_a_password() {
        let mut request = base_request();
        request.auth_scheme = "xoauth2".to_owned();
        request.oauth_token = Some("ya29.token".to_owned());
        request.smtp_pass = "app-password".to_owned();

        let rejected = SmtpError::Send(
            "permanent error (535): 5.7.8 Username and Password not accepted".to_owned(),
        );
        assert!(!xoauth2_unavailable(&request, &rejected));
    }

    #[test]
    fn password_accounts_never_fall_back() {
        let request = base_request();
        let unsupported = SmtpError::Send(
            "client error: No compatible authentication mechanism was found".to_owned(),
        );
        assert!(!xoauth2_unavailable(&request, &unsupported));
    }
}
