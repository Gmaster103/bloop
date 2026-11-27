#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let initial_out = parse_initial_out(&raw, default_output_dir());
    bloop_app::run(initial_out);
}

fn default_output_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home).join("Videos").join("bloop");
    }
    PathBuf::from("bloop")
}

fn parse_initial_out(raw: &[String], fallback: PathBuf) -> PathBuf {
    let mut index = 0;
    while index < raw.len() {
        if raw[index] == "--out" {
            if let Some(val) = raw.get(index + 1) {
                return PathBuf::from(val);
            }
        } else if let Some(val) = raw[index].strip_prefix("--out=") {
            if !val.is_empty() {
                return PathBuf::from(val);
            }
        }
        index += 1;
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_initial_out_uses_fallback_when_omitted() {
        let fallback = PathBuf::from("D:\\fallback");
        assert_eq!(parse_initial_out(&[], fallback.clone()), fallback);
    }

    #[test]
    fn parse_initial_out_reads_space_and_equals_flags() {
        let fallback = PathBuf::from("D:\\fallback");
        assert_eq!(
            parse_initial_out(
                &["--out".to_string(), "D:\\temp\\bloop-m2".to_string()],
                fallback.clone()
            ),
            PathBuf::from("D:\\temp\\bloop-m2")
        );
        assert_eq!(
            parse_initial_out(
                &["--out=D:\\temp\\bloop-m3".to_string()],
                fallback
            ),
            PathBuf::from("D:\\temp\\bloop-m3")
        );
    }
}
