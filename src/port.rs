use std::env;

const INVALID_PORT: &str = "PORT must be a decimal TCP port from 1 to 65535";

pub fn from_env() -> Result<u16, &'static str> {
    match env::var("PORT") {
        Ok(value) => parse(Some(&value)),
        Err(env::VarError::NotPresent) => parse(None),
        Err(env::VarError::NotUnicode(_)) => Err(INVALID_PORT),
    }
}

fn parse(value: Option<&str>) -> Result<u16, &'static str> {
    let Some(value) = value else {
        return Ok(8187);
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID_PORT);
    }
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or(INVALID_PORT)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn absent_port_defaults_to_8187() {
        assert_eq!(parse(None), Ok(8187), "default port 8187");
    }

    #[test]
    fn rejects_invalid_ports() {
        for bad in ["", "0", "65536", "abc", "-1", " 8187"] {
            assert!(parse(Some(bad)).is_err(), "accepted {bad:?}");
        }
    }
}
