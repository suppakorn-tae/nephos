//! Cron schedule validation for the pool backup job (STO-06).
//!
//! A schedule is the five-field cron expression Proxmox runs the job with:
//! minute, hour, day of month, month, day of week. Only what a numeric cron
//! parser accepts is valid here, so an edit that Proxmox would refuse never
//! reaches Proxmox: each field may be `*`, a number, a `low-high` range, or
//! a comma-separated list of those, each optionally carrying a `/step`.
//! Ranges and numbers are checked against the field's own bounds.

/// Validates a five-field cron schedule.
///
/// Returns a user-facing description of what is wrong with `schedule` when
/// it is not a valid expression; `Ok(())` otherwise. The message says what
/// to send, never the parser's internals (UX-03).
pub fn validate(schedule: &str) -> Result<(), String> {
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(
            "the schedule must be five cron fields: minute hour day month \
             weekday, e.g. \"0 1 * * 1\" for weekly"
                .to_owned(),
        );
    }
    // minute, hour, day of month, month, day of week (0 and 7 are Sunday).
    const BOUNDS: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    for (index, field) in fields.iter().enumerate() {
        let (low, high) = BOUNDS[index];
        validate_field(field, low, high)?;
    }
    Ok(())
}

/// Validates one cron field against its bounds (`low`..=`high`).
fn validate_field(field: &str, low: u32, high: u32) -> Result<(), String> {
    if field.is_empty() {
        return Err("a cron field may not be empty".to_owned());
    }
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step = parse_number(step)
                    .map_err(|_| format!("the cron step \"{step}\" is not a number"))?;
                if step == 0 {
                    return Err("a cron step may not be zero".to_owned());
                }
                (range, step)
            }
            None => (part, 0),
        };
        let (start, end) = if range == "*" {
            (low, high)
        } else if let Some((from, to)) = range.split_once('-') {
            let from = parse_number(from).map_err(|_| field_error(range))?;
            let to = parse_number(to).map_err(|_| field_error(range))?;
            if from > to {
                return Err(format!(
                    "the cron range \"{range}\" counts backwards; low comes first"
                ));
            }
            (from, to)
        } else {
            let value = parse_number(range).map_err(|_| field_error(range))?;
            // "5/2" steps from 5 to the field's maximum (Vixie cron).
            (value, if step > 0 { high } else { value })
        };
        if start < low || end > high {
            return Err(format!(
                "the cron field \"{range}\" is outside {low}-{high}"
            ));
        }
    }
    Ok(())
}

/// The message for a field that is not a number, range or `*`.
fn field_error(range: &str) -> String {
    format!("the cron field \"{range}\" is not a number, a low-high range or \"*\"")
}

/// Parses a non-negative decimal number; anything else is refused.
fn parse_number(text: &str) -> Result<u32, ()> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    text.parse().map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::validate;

    #[test]
    fn valid_schedules_are_accepted() {
        for schedule in [
            "0 1 * * 1",
            "30 2 * * 0",
            "*/15 * * * *",
            "0 9-17 * * 1-5",
            "0 0 1 * *",
            "5-59/10 1 * * *",
            "0,30 1-3 * * *",
            "0 1 * 1,6 1",
        ] {
            assert!(validate(schedule).is_ok(), "{schedule}");
        }
    }

    #[test]
    fn invalid_schedules_are_refused() {
        for schedule in [
            "",
            "0 1 * *",
            "0 1 * * 1 2",
            "every monday",
            "60 1 * * 1",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 13 *",
            "* * * * 8",
            "* * * * 1-8",
            "*/0 * * * *",
            "5-1 * * * *",
            "0 1 * * MON",
            "0 1 * * 1-",
            "-1 * * * *",
            "0 1 * * 1/0",
            "@weekly",
        ] {
            assert!(validate(schedule).is_err(), "{schedule:?}");
        }
    }
}
