//! The durable workflow's clock includes time while the host is suspended.
//! An ordinary Tokio Instant remains a separate foreground ceiling.
use super::{guarded, Stop};
use std::future::{poll_fn, Future};
use std::task::Poll;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(super) async fn protect<T>(
    expiry_ms: Option<u64>,
    call: impl Future<Output = T>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<T, Stop> {
    let Some(expiry_ms) = expiry_ms else {
        return guarded(call, cancel, deadline).await;
    };
    if cancel.is_cancelled() {
        return Err(Stop::Cancelled);
    }
    let timer = absolute_timer(expiry_ms).map_err(|_| Stop::Deadline)?;
    let mut call = std::pin::pin!(call);
    // Check the same absolute clock before *polling* the transport, not just
    // before constructing its future. This also fences a simultaneous wake.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Stop::Cancelled),
        _ = tokio::time::sleep_until(deadline) => Err(Stop::Deadline),
        _ = await_timer(&timer) => Err(Stop::Deadline),
        result = poll_fn(|cx| {
            if boot_elapsed_ms().is_none_or(|now| now >= expiry_ms) {
                Poll::Ready(Err(Stop::Deadline))
            } else {
                call.as_mut().poll(cx).map(Ok)
            }
        }) => result,
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn boot_elapsed_ms() -> Option<u64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: the kernel writes a timespec on success, which is checked first.
    let time = unsafe {
        if libc::clock_gettime(libc::CLOCK_BOOTTIME, time.as_mut_ptr()) != 0 {
            return None;
        }
        time.assume_init()
    };
    u64::try_from(time.tv_sec)
        .ok()?
        .checked_mul(1_000)?
        .checked_add(u64::try_from(time.tv_nsec / 1_000_000).ok()?)
}

#[cfg(target_os = "linux")]
type BootTimer = tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>;

#[cfg(target_os = "linux")]
fn absolute_timer(expiry_ms: u64) -> std::io::Result<BootTimer> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: raw is wrapped in a unique, close-on-drop owner after the errno check.
    let raw = unsafe {
        libc::timerfd_create(libc::CLOCK_BOOTTIME, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
    };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let secs = libc::time_t::try_from(expiry_ms / 1_000).map_err(std::io::Error::other)?;
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: secs,
            tv_nsec: ((expiry_ms % 1_000) * 1_000_000) as libc::c_long,
        },
    };
    // SAFETY: fd names a live timer and spec is valid for the call.
    if unsafe {
        libc::timerfd_settime(
            fd.as_raw_fd(),
            libc::TFD_TIMER_ABSTIME,
            &spec,
            std::ptr::null_mut(),
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the unique OwnedFd stays open and unchanged in the reactor.
    unsafe { tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE) }
        .map_err(|error| error.into_parts().1)
}

#[cfg(target_os = "linux")]
async fn await_timer(timer: &BootTimer) {
    // One-shot guard. Readiness or a readiness error both stop admission.
    let _ = timer.readable().await;
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn boot_elapsed_ms() -> Option<u64> {
    None
}
#[cfg(not(target_os = "linux"))]
fn absolute_timer(_expiry_ms: u64) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}
#[cfg(not(target_os = "linux"))]
async fn await_timer(_: &()) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn workflow_boot_timer_stops_pending_transport_before_ordinary_deadline() {
        // Keep Tokio virtual time from auto-advancing while the kernel timer is armed.
        let (release, wait) = std::sync::mpsc::channel();
        let handle = tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(3)));

        let until = boot_elapsed_ms().unwrap() + 20;
        let start = Instant::now();
        let expired = protect(
            Some(until),
            std::future::pending::<()>(),
            &CancellationToken::new(),
            start + Duration::from_secs(100),
        )
        .await;
        assert!(matches!(expired, Err(Stop::Deadline)));
        assert!(boot_elapsed_ms().unwrap() >= until);
        assert_eq!(Instant::now(), start);
        release.send(()).unwrap();
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn expired_boot_deadline_never_polls_the_provider() {
        let future = async { panic!("expired workflow polled a provider") };
        let expired = protect(
            Some(boot_elapsed_ms().unwrap()),
            future,
            &CancellationToken::new(),
            Instant::now() + std::time::Duration::from_secs(10),
        )
        .await;
        assert!(matches!(expired, Err(Stop::Deadline)));
    }
}
