use chrono::{DateTime, Utc};

pub const FINISHED_THRESHOLD: f64 = 0.95;
pub const PAUSED_DAYS: i64 = 30;

pub fn compute_reading_status(
    manual_status: Option<&str>,
    external_status: Option<&str>,
    max_percentage: f64,
    last_updated_at: Option<DateTime<Utc>>,
) -> String {
    if let Some(manual) = manual_status {
        return manual.to_owned();
    }

    if max_percentage >= FINISHED_THRESHOLD {
        return "finished".to_owned();
    }

    if max_percentage > 0.0 {
        if let Some(updated) = last_updated_at
            && (Utc::now() - updated).num_days() >= PAUSED_DAYS
        {
            return "paused".to_owned();
        }
        return "reading".to_owned();
    }

    if let Some(ext) = external_status {
        return ext.to_owned();
    }

    "unread".to_owned()
}
