//! The editor and the agent's approval use the same names for cron presets.

pub const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Custom,
}

impl Repeat {
    pub const EACH: [(Self, &str); 5] = [
        (Self::Hourly, "Hourly"),
        (Self::Daily, "Daily"),
        (Self::Weekdays, "Weekdays"),
        (Self::Weekly, "Weekly"),
        (Self::Custom, "Custom cron"),
    ];

    pub fn from_cron(cron: &str) -> (Self, String, usize) {
        let custom = (Self::Custom, "09:00".into(), 1);
        let fields: Vec<_> = cron.split_whitespace().collect();
        let [minute, hour, "*", "*", days] = fields.as_slice() else {
            return custom;
        };
        if (*minute, *hour, *days) == ("0", "*", "*") {
            return (Self::Hourly, "09:00".into(), 1);
        }
        let (Ok(hour), Ok(minute)) = (hour.parse::<u8>(), minute.parse::<u8>()) else {
            return custom;
        };
        if hour > 23 || minute > 59 {
            return custom;
        }
        let (repeat, day) = match *days {
            "*" => (Self::Daily, 1),
            "1-5" => (Self::Weekdays, 1),
            other => match other.parse::<usize>() {
                Ok(day @ 0..=6) => (Self::Weekly, day),
                _ => return custom,
            },
        };
        (repeat, format!("{hour:02}:{minute:02}"), day)
    }

    pub fn describe(cron: &str) -> String {
        let (repeat, time, day) = Self::from_cron(cron);
        match repeat {
            Self::Hourly => "Every hour".into(),
            Self::Daily => format!("Daily at {time}"),
            Self::Weekdays => format!("Weekdays at {time}"),
            Self::Weekly => format!("{}s at {time}", DAYS[day]),
            Self::Custom => cron.into(),
        }
    }

    pub fn cron(self, time: &str, day: usize, custom: &str) -> Option<String> {
        let days = match self {
            Self::Hourly => return Some("0 * * * *".into()),
            Self::Custom => return Some(custom.trim().into()),
            Self::Daily => "*".to_owned(),
            Self::Weekdays => "1-5".to_owned(),
            Self::Weekly => day.to_string(),
        };
        let (h, m) = time.trim().split_once(':')?;
        if h.len() > 2 || m.len() != 2 || !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (h, m) = (h.parse::<u8>().ok()?, m.parse::<u8>().ok()?);
        (h < 24 && m < 60).then(|| format!("{m} {h} * * {days}"))
    }
}
