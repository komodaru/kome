//! 錠の中身に触れる試験。公開の入口では作れない状態 (誰も起こさずに壊れた錠) を作る。

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use kome::{Contexts, Effect, Error, InstanceId, Kernel, Limits, Ran};

use crate::{Clock, Host, HostFault, Personality};

/// 錠が誰も起こさずに壊れていても、閉じると既に眠っていた者が起きて `Poisoned` で戻る
/// (e7323e7 レビュー §3: close は錠を取れなくても起こす)。
#[test]
fn closing_a_poisoned_host_still_wakes_those_already_asleep() {
    struct Quiet;
    impl Personality<()> for Quiet {
        fn stopped(&mut self, _kernel: &mut Kernel, _contexts: &mut Contexts<()>, _ran: &Ran) -> Result<(), Error> {
            Ok(())
        }
        fn effect(&mut self, _kernel: &mut Kernel, _effect: Effect) -> Result<(), Error> {
            Ok(())
        }
    }
    let kernel = Kernel::new(InstanceId::new(1), Limits::DEFAULT).unwrap();
    let host = Host::new(kernel, Quiet, 1, Clock::elapsed());
    let (asleep, entered) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let waiter = host.clone();
    let waiting = thread::spawn(move || {
        let returned = waiter.wait_until(|_| {
            let _ = asleep.send(());
            false
        });
        let _ = finished.send(returned);
    });
    entered.recv().unwrap();
    // 起こす仕組みを通らずに錠を壊す。
    let poisoner = host.clone();
    let panicked = thread::spawn(move || {
        let _held = poisoner.inner.state.lock();
        panic!("錠を持ったまま、誰も起こさずに panic する");
    })
    .join();
    assert!(panicked.is_err());
    assert_eq!(result.recv_timeout(Duration::from_millis(200)), Err(mpsc::RecvTimeoutError::Timeout), "壊しただけでは誰も起きない");
    assert_eq!(host.close(), Err(HostFault::Poisoned));
    assert_eq!(result.recv_timeout(Duration::from_secs(20)), Ok(Err(HostFault::Poisoned)), "閉じても眠っていた者が起きない");
    waiting.join().unwrap();
}
