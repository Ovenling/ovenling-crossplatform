//! Retry transient swap-chain failures without spinning on a broken device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Frame {
    Presented,
    Retry,
    Fallback,
}

#[derive(Default)]
pub struct Retries<const LIMIT: u8> {
    consecutive: u8,
}
impl<const LIMIT: u8> Retries<LIMIT> {
    pub fn record(&mut self, outcome: Frame, lost: bool) -> Frame {
        if lost {
            return Frame::Fallback;
        }
        match outcome {
            Frame::Presented => {
                self.consecutive = 0;
                Frame::Presented
            }
            Frame::Retry if self.consecutive < LIMIT => {
                self.consecutive += 1;
                Frame::Retry
            }
            _ => Frame::Fallback,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Frame::*, Retries};
    #[test]
    fn transient_failures_are_bounded_and_success_resets_the_budget() {
        let mut retry = Retries::<2>::default();
        assert_eq!(retry.record(Retry, false), Retry);
        assert_eq!(retry.record(Presented, false), Presented);
        assert_eq!(retry.record(Retry, false), Retry);
        assert_eq!(retry.record(Retry, false), Retry);
        assert_eq!(retry.record(Retry, false), Fallback);
    }
    #[test]
    fn device_loss_and_fatal_errors_skip_retries() {
        let mut retry = Retries::<3>::default();
        assert_eq!(retry.record(Presented, true), Fallback);
        assert_eq!(retry.record(Retry, true), Fallback);
        assert_eq!(retry.record(Fallback, false), Fallback);
    }
}
