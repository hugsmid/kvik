//! The S3 sink of `kvik restore`, from the arguments and the usual AWS environment variables (Q-10262).

use std::ffi::OsString;
use std::io::Write;

use kvik::env::Env;
use kvik::{BackupError, SinkError};
use kvik_sink::{Addressing, Credentials, S3Config, S3Sink, SINGLE_PART_LIMIT};

use crate::{Args, Command, Error};

const KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const SECRET: &str = "AWS_SECRET_ACCESS_KEY";
const TOKEN: &str = "AWS_SESSION_TOKEN";
const REGION: [&str; 2] = ["AWS_REGION", "AWS_DEFAULT_REGION"];
const ENDPOINT: [&str; 2] = ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"];

/// Reads one environment variable.
pub(crate) type Var<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Runs `restore` from `a` on the bucket it names; an error shows neither the secret nor the session token.
pub(crate) fn restore(a: &Args, var: Var, env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    let sink = sink(a, var)?;
    let c = &sink.config().credentials;
    let mut secrets = vec![c.secret_access_key.clone()];
    secrets.extend(c.session_token.clone());
    crate::restore::run(a, sink, env, out).map_err(|e| redacted(e, &secrets))
}

/// The sink of [`config`]; contacts nothing.
pub(crate) fn sink(a: &Args, var: Var) -> Result<S3Sink, Error> {
    S3Sink::new(config(a, var)?).map_err(|e| {
        let reason = e.to_string();
        // The sink's own texts echo the values, which may hold credentials.
        setup(if reason.contains("allow_plain_http") {
            "the endpoint must use https: http is accepted only for a loopback host (localhost, 127.0.0.1, [::1])"
        } else if reason.contains("endpoint ") {
            "the endpoint must be https://host[:port], with no path: check --endpoint and AWS_ENDPOINT_URL_S3 or \
             AWS_ENDPOINT_URL"
        } else if reason.contains("invalid region") {
            "the region is not a region name: check --region and AWS_REGION or AWS_DEFAULT_REGION"
        } else if reason.contains("invalid bucket name") {
            "--bucket is not a bucket name"
        } else {
            return setup(reason);
        })
    })
}

/// What the arguments and variables say, arguments first; reads nothing else.
pub(crate) fn config(a: &Args, var: Var) -> Result<S3Config, Error> {
    let Command::Restore {
        bucket,
        region,
        endpoint,
        ..
    } = &a.command
    else {
        return Err(Error::Usage("not a restore command".into()));
    };
    let bucket = bucket_name(bucket)?;
    let region = chosen(region, var, REGION)?.ok_or_else(|| {
        setup("no region: give --region, or set AWS_REGION or AWS_DEFAULT_REGION (an S3-compatible service has one too)")
    })?;
    let (endpoint, addressing) = match chosen(endpoint, var, ENDPOINT)? {
        Some(e) if e.contains('@') => {
            return Err(setup(
                "the endpoint must not hold a user name or password: give https://host[:port], and the credentials \
                 in AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY",
            ));
        }
        Some(e) => (e, Addressing::Path),
        None => {
            if !region
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            {
                return Err(setup(
                    "the region is not a region name: check --region and AWS_REGION or AWS_DEFAULT_REGION",
                ));
            }
            // The wildcard certificate covers one label, so not a dotted bucket name (Q-12986).
            let style = if bucket.contains('.') {
                Addressing::Path
            } else {
                Addressing::VirtualHost
            };
            (format!("https://s3.{region}.amazonaws.com"), style)
        }
    };
    let credentials = credentials(var)?;
    // The default limit is below the largest log segment (Q-12988).
    Ok(S3Config::new(endpoint, region, bucket, credentials)
        .with_addressing(addressing)
        .with_max_object_size(SINGLE_PART_LIMIT))
}

fn setup(what: impl Into<String>) -> Error {
    Error::Setup(what.into())
}

/// The name in `name` or `s3://name`, with or without a trailing slash.
fn bucket_name(given: &str) -> Result<&str, Error> {
    let name = given.strip_prefix("s3://").unwrap_or(given);
    let name = name.strip_suffix('/').unwrap_or(name);
    if name.is_empty() || name.contains(['/', ':', '@']) {
        return Err(setup(
            "--bucket takes a bucket's name or s3://name, with no key prefix, credentials or other scheme; give the \
             address of an S3-compatible service with --endpoint",
        ));
    }
    Ok(name)
}

/// The argument, else the first of `names` that is set.
fn chosen(argument: &Option<String>, var: Var, names: [&str; 2]) -> Result<Option<String>, Error> {
    if argument.is_some() {
        return Ok(argument.clone());
    }
    for name in names {
        if let Some(v) = text(var, name)? {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// A variable's value; an empty one counts as absent, and an error names the variable alone.
fn text(var: Var, name: &str) -> Result<Option<String>, Error> {
    let Some(v) = var(name).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match v.into_string() {
        Ok(v) if v.bytes().all(|c| c.is_ascii_graphic()) => Ok(Some(v)),
        _ => Err(setup(format!(
            "{name} holds white space or a character that is not printable ASCII: set it again"
        ))),
    }
}

fn credentials(var: Var) -> Result<Credentials, Error> {
    let (id, secret, token) = (text(var, KEY_ID)?, text(var, SECRET)?, text(var, TOKEN)?);
    let missing = match (id, secret) {
        (Some(id), Some(secret)) => {
            let c = Credentials::new(id, secret);
            return Ok(match token {
                Some(t) => c.with_session_token(t),
                None => c,
            });
        }
        (None, None) => format!("{KEY_ID} and {SECRET} are not set: set both"),
        (None, _) => format!("{KEY_ID} is not set: set it"),
        (_, None) => format!("{SECRET} is not set: set it"),
    };
    Err(setup(format!(
        "{missing} in the environment (and {TOKEN} for temporary credentials); profiles and credential files are not \
         read"
    )))
}

/// `e` without the secrets a server's reply may have echoed.
fn redacted(e: Error, secrets: &[String]) -> Error {
    let clean = |reason: String| secrets.iter().fold(reason, |r, s| redact(&r, s));
    let Error::Restore(e) = e else {
        return e;
    };
    Error::Restore(match e {
        BackupError::Sink(SinkError::Failed { reason }) => BackupError::Sink(SinkError::Failed {
            reason: clean(reason),
        }),
        BackupError::Sink(SinkError::Transient { reason }) => {
            BackupError::Sink(SinkError::Transient {
                reason: clean(reason),
            })
        }
        BackupError::RestoreFailed { file_id, reason } => BackupError::RestoreFailed {
            file_id,
            reason: clean(reason),
        },
        e => e,
    })
}

/// Replaces `secret` in `text`, and any prefix of it that is not short: the sink clips a server's message, which may
/// cut a secret off.
fn redact(text: &str, secret: &str) -> String {
    const SHORT: usize = 8;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let same = rest
            .bytes()
            .zip(secret.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        if same > 0 && (same == secret.len() || same >= SHORT) {
            out.push_str("[redacted]");
            // The secret is ASCII, so the match ends on a character boundary.
            rest = &rest[same..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
#[path = "bucket_tests.rs"]
mod tests;
