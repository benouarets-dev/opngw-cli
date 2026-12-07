//! `opngw app connect`: pairs the opngw app or Authenticator with the signed-in account through a
//! one-time QR code (opngw ADR-0163 §2 and its addendum): the same code the console's sign-in
//! settings show, printed in the terminal.

use std::io::{BufRead, Write};

use http::{Method, StatusCode};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Client, Error, write};

#[derive(Debug, Deserialize)]
struct Pairing {
    url: String,
    expires_at: String,
}

#[derive(Serialize)]
struct Printed<'a> {
    url: &'a str,
    client: &'a str,
    expires_at: &'a str,
}

/// The QR code of `url` in Unicode half blocks (two modules per character row), dark on light.
pub(crate) fn qr(url: &str) -> Result<String, Error> {
    let code = QrCode::new(url.as_bytes()).map_err(|e| Error::Invalid(format!("QR code: {e}")))?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

async fn pairing(client: &Client, which: &str) -> Result<Pairing, Error> {
    client
        .call(
            Method::POST,
            "/me/app-pairings",
            Some(&json!({ "client": which })),
        )
        .await
        .map_err(|e| match e {
            Error::Api(StatusCode::FORBIDDEN, _) => Error::Usage(
                "connecting an app needs your own login (opngw login); tokens cannot do it".into(),
            ),
            other => other,
        })
}

/// Prints a pairing code; on a terminal, Enter prints a new one and `q` quits.
///
/// # Errors
///
/// Fails when the server refuses (a token instead of a login) or cannot be reached.
pub(crate) async fn run(
    client: &Client,
    authenticator: bool,
    json: bool,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let which = if authenticator {
        "authenticator"
    } else {
        "app"
    };
    let name = if authenticator {
        "Authenticator"
    } else {
        "the opngw app"
    };
    if json {
        let pairing = pairing(client, which).await?;
        let printed = Printed {
            url: &pairing.url,
            client: which,
            expires_at: &pairing.expires_at,
        };
        let text =
            serde_json::to_string_pretty(&printed).map_err(|e| Error::Document(e.to_string()))?;
        return write(out, &format!("{text}\n"));
    }
    let mut input = input;
    loop {
        let pairing = pairing(client, which).await?;
        write(
            out,
            &format!(
                "Scan with your phone to connect {name}:\n\n{}\n{}\nValid until {} (5 minutes, once).\n",
                qr(&pairing.url)?,
                pairing.url,
                pairing.expires_at
            ),
        )?;
        let Some(lines) = input.as_mut() else {
            return Ok(());
        };
        write(out, "Enter: new code, q: quit\n")?;
        let mut line = String::new();
        let read = lines
            .read_line(&mut line)
            .map_err(|e| Error::Io("standard input".into(), e))?;
        if read == 0 || line.trim().eq_ignore_ascii_case("q") {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_qr_code_is_unicode_half_blocks() {
        let code = qr("https://console.example.com/app/connect?code=abc").unwrap();
        assert!(code.lines().count() > 10);
        assert!(
            code.chars()
                .all(|c| matches!(c, ' ' | '█' | '▀' | '▄' | '\n'))
        );
    }
}
