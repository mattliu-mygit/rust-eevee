//! `signals`: each case in a child test process, since a signal's handler and the stop flag are
//! the whole process's.

mod support;

use std::os::unix::process::CommandExt;
use std::process::Command;

use eevee_os::signals::{blocked, catch, clear, ignore, stopping};
use support::in_child;

/// The variable a child sets before it executes itself again, for the second half of a case.
const EXECUTED: &str = "EEVEE_OS_TEST_EXECUTED";

/// The stop signals this thread has blocked.
fn blocked_now() -> Vec<libc::c_int> {
    // SAFETY: the set is valid for the calls; a null new set only reads the mask.
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask);
        [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
            .into_iter()
            .filter(|&signal| libc::sigismember(&mask, signal) == 1)
            .collect()
    }
}

/// Sends `signal` to this process.
fn send(signal: libc::c_int) {
    // SAFETY: kill to this process's own ID.
    assert_eq!(unsafe { libc::kill(libc::getpid(), signal) }, 0);
}

/// Sends `signal` to this thread, so it waits on this thread while this thread blocks it: one
/// sent to the process could wait on another of the test harness's threads, which keep the mask
/// they inherited.
fn send_here(signal: libc::c_int) {
    // SAFETY: pthread_kill to this thread.
    assert_eq!(
        unsafe { libc::pthread_kill(libc::pthread_self(), signal) },
        0
    );
}

/// Waits briefly for a signal sent to this process to be handled on some thread.
fn until_stopping() -> bool {
    for _ in 0..500 {
        if stopping() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    false
}

#[test]
fn each_stop_signal_sets_the_flag_instead_of_ending_the_process() {
    for name in ["INT", "TERM", "HUP"] {
        if in_child(
            "each_stop_signal_sets_the_flag_instead_of_ending_the_process",
            &[("SIGNAL", name)],
        ) {
            let signal = match std::env::var("SIGNAL").unwrap().as_str() {
                "INT" => libc::SIGINT,
                "TERM" => libc::SIGTERM,
                _ => libc::SIGHUP,
            };
            assert!(!stopping(), "nothing is stopping before catch");
            let flag = catch();
            assert!(std::ptr::eq(flag, catch()), "one flag");
            send(signal);
            assert!(until_stopping(), "the signal set the flag");
            return;
        }
    }
}

#[test]
fn the_signals_stay_blocked_across_an_exec_and_wait_for_catch() {
    if !in_child(
        "the_signals_stay_blocked_across_an_exec_and_wait_for_catch",
        &[],
    ) {
        return;
    }
    if std::env::var_os(EXECUTED).is_none() {
        let _blocked = blocked();
        let error = Command::new(std::env::current_exe().unwrap())
            .args(std::env::args_os().skip(1))
            .env(EXECUTED, "1")
            .exec();
        panic!("the exec failed: {error}");
    }
    // The program the exec started: the signals are still blocked, so one sent now waits.
    assert_eq!(blocked_now(), [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    send_here(libc::SIGTERM);
    assert!(!stopping());
    catch();
    assert!(blocked_now().is_empty(), "catch unblocks them");
    assert!(until_stopping(), "the pending TERM reached the handler");
}

#[test]
fn dropping_the_block_puts_the_mask_back() {
    if !in_child("dropping_the_block_puts_the_mask_back", &[]) {
        return;
    }
    catch();
    let block = blocked();
    assert_eq!(blocked_now(), [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]);
    send_here(libc::SIGHUP);
    assert!(!stopping(), "it waits while blocked");
    drop(block);
    assert!(blocked_now().is_empty());
    assert!(until_stopping());
}

/// Once ignored, a stop signal neither ends the process nor sets the flag, which keeps what it
/// held until `clear` forgets it.
#[test]
fn ignore_keeps_the_flag_and_clear_forgets_it() {
    if !in_child("ignore_keeps_the_flag_and_clear_forgets_it", &[]) {
        return;
    }
    clear();
    assert!(!stopping(), "nothing to forget before catch");
    catch();
    send(libc::SIGTERM);
    assert!(until_stopping());
    ignore();
    send(libc::SIGTERM);
    send(libc::SIGINT);
    send(libc::SIGHUP);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(stopping(), "the flag stays set");
    clear();
    assert!(!stopping());
    send(libc::SIGTERM);
    assert!(!until_stopping(), "an ignored signal sets nothing");
}
