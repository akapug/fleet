
use super::{civil_from_days, UtcTimestamp, DAY};

/// A time that may be missing. One that is not finite or is below zero is missing, so the words read `?`.
pub trait TimeOf {
    fn moment(self) -> Option<f64>;
}

impl TimeOf for f64 {
    fn moment(self) -> Option<f64> {
        (self.is_finite() && self >= 0.0).then_some(self)
    }
}

impl TimeOf for Option<f64> {
    fn moment(self) -> Option<f64> {
        self.filter(|t| t.is_finite() && *t >= 0.0)
    }
}

fn day_and_hm(at: Option<f64>) -> Option<(String, String)> {
    let secs = UtcTimestamp::from_unix_parts(at?.floor() as i64, 0)?.unix_parts().0;
    let (_, m, d) = civil_from_days(secs.div_euclid(DAY));
    let rest = secs.rem_euclid(DAY);
    Some((format!("{m:02}-{d:02}"), format!("{:02}:{:02}", rest / 3600, rest / 60 % 60)))
}

pub fn clock_hm<T: TimeOf>(at: T) -> String {
    day_and_hm(at.moment()).map_or("?".to_owned(), |(_, hm)| format!("{hm}Z"))
}

pub fn clock_day_hm<T: TimeOf>(at: T) -> String {
    day_and_hm(at.moment()).map_or("?".to_owned(), |(day, hm)| format!("{day} {hm}Z"))
}

#[cfg(test)]
mod tests {
    use super::{clock_day_hm, clock_hm};

    #[test]
    fn the_two_words_of_a_moment_none_and_below_zero() {
        assert_eq!(clock_hm(1_767_322_496.0), "02:54Z");
        assert_eq!(clock_day_hm(1_767_322_496.0), "01-02 02:54Z");
        assert_eq!(clock_hm(None), "?");
        assert_eq!(clock_day_hm(Some(-1.0)), "?");
        assert_eq!(clock_day_hm(f64::NAN), "?");
    }
}