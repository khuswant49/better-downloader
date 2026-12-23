//! Any other link: already the file. One small request finds out where it
//! really is, and what it is called.

use super::{ExtractCtx, ResolveError, Resolved};
use crate::download::{check_status, DlError};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_DISPOSITION};

pub async fn resolve(ctx: &ExtractCtx, url: &str) -> Result<Resolved, ResolveError> {
    if url.contains("://drive.google.com/drive/") {
        return Err(ResolveError::Dead("This is a Google Drive folder. Open it, select the files, and copy their links instead".into()));
    }
    let drive = crate::util::drive_download(url);
    let url = drive.as_deref().unwrap_or(url);
    let resp = ctx
        .files
        .get(url)
        .header("Accept", "*/*")
        .header(ACCEPT_ENCODING, "identity")
        .header("Range", "bytes=0-0")
        .send()
        .await
        .map_err(|e| {
            if e.is_redirect() {
                ResolveError::Dead("The link redirects somewhere this app won't follow".into())
            } else if e.is_builder() {
                ResolveError::Dead("That link isn't valid".into())
            } else if e.is_timeout() {
                ResolveError::Retry("The server doesn't answer".into())
            } else {
                ResolveError::Retry("Can't connect to the server".into())
            }
        })?;
    match check_status(&resp) {
        Ok(()) => {}
        Err(DlError::LinkDead(m)) if drive.is_some() => {
            return Err(ResolveError::Dead(match m.as_str() {
                "HTTP 404" | "HTTP 410" => format!("The file isn't on Google Drive any more ({m})"),
                "HTTP 401" | "HTTP 403" => format!("Google Drive refuses this link ({m}). Share the file with \"Anyone with the link\""),
                _ => "Google Drive shows a page instead of the file. Share it with \"Anyone with the link\". \
                      Files over about 100 MB, or downloaded too often, need a browser"
                    .into(),
            }));
        }
        Err(DlError::LinkDead(m)) => {
            return Err(ResolveError::Dead(match m.as_str() {
                "HTTP 401" | "HTTP 403" => format!("The server refuses this link ({m}). It may need a sign-in or have expired"),
                "HTTP 404" | "HTTP 410" => format!("The file isn't there any more ({m})"),
                _ => "This link opens a web page, not a file. Copy the download link itself".into(),
            }));
        }
        Err(e) => return Err(ResolveError::Retry(e.to_string())),
    }
    let name = resp
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| disposition_name(&String::from_utf8_lossy(v.as_bytes())))
        .or_else(|| {
            // `…/latest` that redirects to `…/tool-1.4.zip`.
            let has_ext = |n: &str| n.rsplit_once('.').is_some_and(|(_, e)| (2..=5).contains(&e.len()));
            let landed = crate::util::filename_for(resp.url().as_str());
            (has_ext(&landed) && !has_ext(&crate::util::filename_for(url))).then_some(landed)
        });
    Ok(Resolved { url: resp.url().to_string(), cookies: None, name })
}

/// The file name in a Content-Disposition header, the encoded form first.
fn disposition_name(h: &str) -> Option<String> {
    let param = |key: &str| {
        let low = h.to_ascii_lowercase();
        let mut from = 0;
        while let Some(i) = low[from..].find(key).map(|i| i + from) {
            // `filename=` must not match inside another word.
            if i == 0 || matches!(low.as_bytes()[i - 1], b';' | b' ' | b'\t') {
                let v = h[i + key.len()..].trim_start();
                return Some(match v.strip_prefix('"') {
                    Some(q) => q.split('"').next().unwrap_or("").to_string(),
                    None => v.split(';').next().unwrap_or("").trim().to_string(),
                });
            }
            from = i + key.len();
        }
        None
    };
    let name = param("filename*=")
        .and_then(|v| {
            let mut it = v.splitn(3, '\'');
            let (_, _, text) = (it.next()?, it.next()?, it.next()?);
            Some(percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned())
        })
        .or_else(|| param("filename="))?;
    // Some servers send a whole path.
    let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim().to_string();
    (!name.is_empty()).then(|| crate::util::sanitize_filename(&name))
}

#[cfg(test)]
mod tests {
    use super::disposition_name as n;

    #[test]
    fn names_from_the_server() {
        assert_eq!(n("attachment; filename=\"a b.zip\"").as_deref(), Some("a b.zip"));
        assert_eq!(n("attachment; filename=repo-main.zip").as_deref(), Some("repo-main.zip"));
        assert_eq!(n("attachment; filename=x.zip; filename*=UTF-8''na%C3%AFve.zip").as_deref(), Some("naïve.zip"));
        assert_eq!(n("attachment; filename=\"..\\..\\evil.exe\"").as_deref(), Some("evil.exe"));
        assert_eq!(n("inline"), None);
    }
}
