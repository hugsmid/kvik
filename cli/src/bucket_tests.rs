use super::*;

const PAIR: [(&str, &str); 2] = [(KEY_ID, "ID0"), (SECRET, "hush-hush-hush")];

fn args(rest: &str) -> Args {
    let words: Vec<String> = format!("restore --store s --key-file k {rest}")
        .split_whitespace()
        .map(String::from)
        .collect();
    Args::parse(&words, None).unwrap()
}

/// [`config`] of `rest` with the key pair and `vars` set.
fn configured(rest: &str, vars: &[(&str, &str)]) -> Result<S3Config, Error> {
    let all = [&PAIR, vars].concat();
    config(&args(rest), &|name| lookup(&all, name))
}

fn lookup(vars: &[(&str, &str)], name: &str) -> Option<OsString> {
    let (_, v) = vars.iter().rev().find(|(k, _)| *k == name)?;
    Some(OsString::from(v))
}

fn made(rest: &str) -> Result<S3Sink, Error> {
    sink(&args(rest), &|name| lookup(&PAIR, name))
}

fn refusal<T>(r: Result<T, Error>) -> String {
    let Err(e) = r else {
        panic!("not refused");
    };
    assert!(matches!(e, Error::Setup(_)), "{e}");
    assert_eq!(e.exit_code(), 2);
    e.to_string()
}

#[test]
fn a_region_is_the_argument_then_aws_region_then_the_default_region() {
    let second = ("AWS_DEFAULT_REGION", "r-3");
    let first = ("AWS_REGION", "r-2");
    let region = |rest: &str, vars: &[_]| configured(rest, vars).unwrap().region;
    assert_eq!(region("--bucket b --region r-1", &[first, second]), "r-1");
    assert_eq!(region("--bucket b", &[first, second]), "r-2");
    assert_eq!(region("--bucket b", &[second]), "r-3");
    assert_eq!(region("--bucket b", &[("AWS_REGION", ""), second]), "r-3");
}

#[test]
fn no_region_is_refused_with_all_three_names_also_with_an_endpoint() {
    for rest in ["--bucket b", "--bucket b --endpoint https://o.test"] {
        let e = refusal(configured(rest, &[]));
        for name in ["--region", "AWS_REGION", "AWS_DEFAULT_REGION"] {
            assert!(e.contains(name), "{e}");
        }
    }
}

#[test]
fn an_endpoint_is_the_argument_then_the_s3_variable_then_the_general_one() {
    let first = ("AWS_ENDPOINT_URL_S3", "https://two.test");
    let second = ("AWS_ENDPOINT_URL", "https://three.test");
    let plain = "--bucket b --region r";
    let given = format!("{plain} --endpoint https://one.test");
    for (rest, vars, want) in [
        (&given[..], &[first, second][..], "https://one.test"),
        (plain, &[first, second], "https://two.test"),
        (plain, &[second], "https://three.test"),
    ] {
        let c = configured(rest, vars).unwrap();
        assert_eq!(c.endpoint, want);
        assert_eq!(c.addressing, Addressing::Path);
    }
}

#[test]
fn without_an_endpoint_the_bucket_is_a_virtual_host_unless_its_name_has_a_dot() {
    for (bucket, style) in [
        ("backups", Addressing::VirtualHost),
        ("back.ups", Addressing::Path),
    ] {
        let rest = format!("--bucket {bucket} --region r-1");
        let c = configured(&rest, &[]).unwrap();
        assert_eq!(c.endpoint, "https://s3.r-1.amazonaws.com");
        assert_eq!(c.addressing, style, "{bucket}");
        made(&rest).unwrap();
    }
    refusal(configured("--bucket b --region r.1", &[]));
}

#[test]
fn http_is_accepted_for_a_loopback_host_alone() {
    let at = |e: &str| made(&format!("--bucket b --region r --endpoint {e}"));
    for ok in [
        "http://127.0.0.1:9000",
        "http://[::1]:9000",
        "http://localhost",
        "https://o.test",
    ] {
        assert!(at(ok).is_ok(), "{ok}");
    }
    let e = refusal(at("http://o.test"));
    assert!(e.contains("https") && e.contains("loopback"), "{e}");
    assert!(!e.contains("allow_plain_http"), "{e}");
}

#[test]
fn a_bucket_is_a_name_or_an_s3_url_with_no_prefix() {
    for given in ["backups", "s3://backups", "s3://backups/"] {
        let c = configured(&format!("--bucket {given} --region r"), &[]).unwrap();
        assert_eq!(c.bucket, "backups", "{given}");
    }
    for given in [
        "s3://backups/a",
        "backups/a",
        "https://backups",
        "s3://",
        "user@backups",
    ] {
        let rest = format!("--bucket {given} --region r --endpoint https://o.test");
        let e = refusal(configured(&rest, &[]));
        assert!(e.contains("--bucket"), "{e}");
    }
}

#[test]
fn a_refused_endpoint_bucket_or_region_is_not_echoed() {
    for rest in [
        "--bucket b --region r --endpoint https://user:pw0rd@o.test",
        "--bucket b --region r --endpoint https://o.test/pw0rd",
        "--bucket b --region r --endpoint pw0rd",
        "--bucket s3://user:pw0rd@b --region r",
        "--bucket pw0rd? --region r --endpoint https://o.test",
        "--bucket b --region pw0rd/ --endpoint https://o.test",
    ] {
        let e = refusal(made(rest));
        assert!(!e.contains("pw0rd"), "{e}");
    }
    let e = refusal(configured(
        "--bucket b --region r",
        &[("AWS_ENDPOINT_URL", "https://user:pw0rd@o.test")],
    ));
    assert!(!e.contains("pw0rd"), "{e}");
}

#[test]
fn an_absent_or_empty_credential_is_named_and_files_are_not_read() {
    let rest = "--bucket b --region r";
    for (id, secret, named, unnamed) in [
        ("", "pw0rd", KEY_ID, Some(SECRET)),
        ("ID0", "", SECRET, Some(KEY_ID)),
        ("", "", KEY_ID, None),
    ] {
        let e = refusal(configured(rest, &[(KEY_ID, id), (SECRET, secret)]));
        assert!(e.contains(named) && e.contains("not read"), "{e}");
        assert!(unnamed.is_none_or(|n| !e.contains(n)), "{e}");
        assert!(!e.contains("pw0rd"), "{e}");
    }
    let e = refusal(config(&args(rest), &|_| None));
    assert!(e.contains(KEY_ID) && e.contains(SECRET), "{e}");
}

#[test]
fn a_credential_with_white_space_or_control_characters_is_named_never_shown() {
    for name in [KEY_ID, SECRET, TOKEN] {
        for bad in ["pw0rd ", "pw0rd\n", "pw 0rd", "pw0rd\u{7}", "pw0rdé"] {
            let e = refusal(configured("--bucket b --region r", &[(name, bad)]));
            assert!(e.contains(name) && !e.contains("0rd"), "{e}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_credential_that_is_not_utf_8_is_named() {
    use std::os::unix::ffi::OsStringExt;
    let var = |name: &str| match name {
        SECRET => Some(OsString::from_vec(vec![b'x', 0xff])),
        _ => lookup(&PAIR, name),
    };
    let e = refusal(config(&args("--bucket b --region r"), &var));
    assert!(e.contains(SECRET), "{e}");
}

#[test]
fn a_session_token_is_optional() {
    let rest = "--bucket b --region r";
    let token = |vars: &[_]| configured(rest, vars).unwrap().credentials.session_token;
    assert_eq!(token(&[]), None);
    assert_eq!(token(&[(TOKEN, "")]), None);
    assert_eq!(token(&[(TOKEN, "t0ken")]).as_deref(), Some("t0ken"));
}

#[test]
fn an_object_may_be_as_large_as_one_upload() {
    let c = configured("--bucket b --region r", &[]).unwrap();
    assert_eq!(c.max_object_size, SINGLE_PART_LIMIT);
    assert!(!c.allow_plain_http);
}

#[test]
fn an_echoed_secret_is_redacted_whole_or_cut_off() {
    let secret = "0123456789abcdef";
    for (text, want) in [
        ("é 0123456789abcdef é", "é [redacted] é"),
        ("token 0123456789ab", "token [redacted]"),
        ("0123456789abcdef0123456789abcdef", "[redacted][redacted]"),
        ("at 0123 of 0", "at 0123 of 0"),
        ("cut 0123456", "cut 0123456"),
        ("cut 01234567", "cut [redacted]"),
    ] {
        assert_eq!(redact(text, secret), want);
    }
    assert_eq!(redact("a pw b", "pw"), "a [redacted] b");
    let reason = || format!("x {secret}");
    let secrets = [secret.to_owned()];
    for e in [
        BackupError::Sink(SinkError::Failed { reason: reason() }),
        BackupError::Sink(SinkError::Transient { reason: reason() }),
        BackupError::RestoreFailed {
            file_id: 1,
            reason: reason(),
        },
    ] {
        let e = redacted(Error::Restore(e), &secrets).to_string();
        assert!(e.contains("x [redacted]"), "{e}");
    }
}
