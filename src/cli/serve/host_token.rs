use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

const TOKEN_LEN: usize = 64;
const INVALID_ENV: &str = "Set AOE_SERVE_TOKEN to exactly 64 hexadecimal characters.";
const INVALID_FILE: &str =
    "Put exactly 64 hexadecimal characters in the file passed to --token-file.";

pub(super) fn read(env: Option<OsString>, path: Option<&Path>) -> io::Result<Option<String>> {
    match (env, path) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(io::Error::other(
            "Set either AOE_SERVE_TOKEN or --token-file, not both.",
        )),
        (Some(value), None) => value
            .into_string()
            .map_err(|_| io::Error::other(INVALID_ENV))
            .and_then(|token| validate(token, INVALID_ENV))
            .map(Some),
        (None, Some(path)) => {
            if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
                return Err(unreadable_file());
            }
            read_file_token(File::open(path).map_err(|_| unreadable_file())?).map(Some)
        }
    }
}

fn read_file_token(file: impl Read) -> io::Result<String> {
    let mut token = String::new();
    // Allow one CRLF and read one extra byte to detect trailing data.
    file.take((TOKEN_LEN + 3) as u64)
        .read_to_string(&mut token)
        .map_err(|error| match error.kind() {
            io::ErrorKind::InvalidData => io::Error::other(INVALID_FILE),
            _ => unreadable_file(),
        })?;
    if token.ends_with('\n') {
        token.pop();
        if token.ends_with('\r') {
            token.pop();
        }
    }
    validate(token, INVALID_FILE)
}

fn validate(token: String, message: &'static str) -> io::Result<String> {
    if token.len() == TOKEN_LEN && token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(token)
    } else {
        Err(io::Error::other(message))
    }
}

fn unreadable_file() -> io::Error {
    io::Error::other("Cannot read --token-file. Choose a readable token file.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789ABCDEF0123456789abcdef0123456789ABCDEF";

    #[test]
    fn host_token_input_preserves_bytes_and_never_falls_back_on_error() {
        assert_eq!(read(None, None).unwrap(), None);
        assert_eq!(
            read(Some(TOKEN.into()), None).unwrap().as_deref(),
            Some(TOKEN)
        );
        let error = read(Some(TOKEN.into()), Some(Path::new(""))).unwrap_err();
        assert!(error.to_string().contains("not both"));
        let error = read(None, Some(Path::new(""))).unwrap_err();
        assert!(error.to_string().contains("Cannot read"));
        for invalid in [String::new(), format!("{TOKEN}\n"), "g".repeat(TOKEN_LEN)] {
            let error = read(Some(invalid.into()), None).unwrap_err();
            assert!(error.to_string().contains("AOE_SERVE_TOKEN"));
            assert!(!error.to_string().contains(TOKEN));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            assert!(read(Some(OsString::from_vec(vec![0xff; TOKEN_LEN])), None).is_err());
        }
    }

    #[test]
    fn token_file_accepts_at_most_one_line_ending() {
        for suffix in ["", "\n", "\r\n"] {
            assert_eq!(
                read_file_token(format!("{TOKEN}{suffix}").as_bytes()).unwrap(),
                TOKEN
            );
        }
        for suffix in ["\r", "\n\n", "\r\n\n", " ", "\nextra"] {
            assert!(read_file_token(format!("{TOKEN}{suffix}").as_bytes()).is_err());
        }
        assert!(read_file_token(&b"\xff"[..]).is_err());
    }
}
