pub fn utc_date_ms(input: &str, time: jiff::civil::Time) -> Option<u64> {
    let date = jiff::civil::Date::strptime("%Y-%m-%d", input).ok()?;
    let timestamp = jiff::tz::TimeZone::UTC
        .to_timestamp(date.to_datetime(time))
        .ok()?;
    timestamp.as_millisecond().try_into().ok()
}

pub fn format_timestamp(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return "-".to_string();
    }
    let secs = (ts_ms / 1000) as i64;
    jiff::Timestamp::from_second(secs)
        .map(|dt| dt.strftime("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|_| "-".to_string())
}

/// Like [`format_timestamp`] but without seconds (`YYYY-MM-DD HH:MM`).
pub fn format_timestamp_short(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return "-".to_string();
    }
    let secs = (ts_ms / 1000) as i64;
    jiff::Timestamp::from_second(secs)
        .map(|dt| dt.strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|_| "-".to_string())
}

pub fn get_time_since(ts_ms: u64) -> String {
    if ts_ms == 0 {
        return "-".to_string();
    }

    let now = jiff::Timestamp::now().as_millisecond() as u64;
    if ts_ms > now {
        return "just now".to_string();
    }

    let diff_secs = (now - ts_ms) / 1000;

    if diff_secs < 60 {
        return "just now".to_string();
    }

    let minutes = diff_secs / 60;
    if minutes < 60 {
        return if minutes == 1 {
            "1 minute ago".to_string()
        } else {
            format!("{minutes} minutes ago")
        };
    }

    let hours = minutes / 60;
    if hours < 24 {
        return if hours == 1 {
            "1 hour ago".to_string()
        } else {
            format!("{hours} hours ago")
        };
    }

    let days = hours / 24;
    if days < 30 {
        return if days == 1 {
            "1 day ago".to_string()
        } else {
            format!("{days} days ago")
        };
    }

    let months = days / 30;
    if months < 12 {
        return if months == 1 {
            "1 month ago".to_string()
        } else {
            format!("{months} months ago")
        };
    }

    let years = months / 12;
    if years == 1 {
        "1 year ago".to_string()
    } else {
        format!("{years} years ago")
    }
}

pub fn format_duration_ms(ms: u64) -> String {
    let secs = ms / 1000;
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;

    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::time;

    #[test]
    fn utc_date_boundaries_and_display() {
        let start = utc_date_ms("2024-02-29", time(0, 0, 0, 0)).unwrap();
        let end = utc_date_ms("2024-02-29", time(23, 59, 59, 0)).unwrap();
        assert_eq!(end - start, 86_399_000);
        assert_eq!(format_timestamp(start), "2024-02-29 00:00:00");
        assert_eq!(format_timestamp_short(end), "2024-02-29 23:59");
        assert_eq!(format_timestamp(end + 1000), "2024-03-01 00:00:00");
        assert_eq!(format_timestamp(0), "-");
        assert_eq!(format_timestamp(u64::MAX), "-");
        assert_eq!(utc_date_ms("2023-02-29", time(0, 0, 0, 0)), None);
        assert_eq!(utc_date_ms("1969-12-31", time(0, 0, 0, 0)), None);
    }
}
