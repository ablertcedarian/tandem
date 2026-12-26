//! Auto-switching subscriptions (`accounts.auto_switch`): when a thread's account runs out, the
//! thread moves to the next account of the same harness that can still run, in a fixed order:
//! the existing login (account 0) first, then added accounts in the order they were added. The
//! search starts after the current account and wraps, so accounts are used up one at a time.
//! With `accounts.own_login_last` the existing login goes to the end of that order instead, and
//! threads that name no account start on the first added one that can run.

use tandem_proto::{AccountId, AccountInfo, AuthState, HarnessRef};

/// Whether an account can take a turn now, apart from its usage limit.
pub fn usable(a: &AccountInfo) -> bool {
    !matches!(a.auth, AuthState::SignedOut | AuthState::Expired)
}

/// A harness's accounts in the order they are used.
fn line<'a>(
    accounts: &'a [AccountInfo],
    harness: &HarnessRef,
    own_login_last: bool,
) -> Vec<&'a AccountInfo> {
    let mut line: Vec<&AccountInfo> = accounts.iter().filter(|a| &a.harness == harness).collect();
    // Stable: account 0 at one end, the rest keep their stored order.
    line.sort_by_key(|a| a.is_default == own_login_last);
    line
}

/// The added account a thread that names none should start on under `accounts.own_login_last`;
/// `None` when only the existing login is left.
pub fn first_added(
    accounts: &[AccountInfo],
    harness: &HarnessRef,
    limited: impl Fn(AccountId) -> bool,
) -> Option<AccountId> {
    line(accounts, harness, true)
        .into_iter()
        .find(|a| !a.is_default && usable(a) && !limited(a.account_id))
        .map(|a| a.account_id)
}

/// The account to continue on after `current`, if any can.
pub fn next_in_line(
    accounts: &[AccountInfo],
    harness: &HarnessRef,
    current: AccountId,
    own_login_last: bool,
    limited: impl Fn(AccountId) -> bool,
) -> Option<AccountId> {
    let line = line(accounts, harness, own_login_last);
    let at = line.iter().position(|a| a.account_id == current);
    let start = at.map_or(0, |i| i + 1);
    (0..line.len())
        .map(|k| line[(start + k) % line.len()])
        .find(|a| a.account_id != current && usable(a) && !limited(a.account_id))
        .map(|a| a.account_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::{AccountKind, HarnessKind};

    fn acct(n: u8, harness: HarnessKind, default: bool, auth: AuthState) -> AccountInfo {
        AccountInfo {
            account_id: AccountId::from_parts(1_700_000_000_000 + u64::from(n), [n; 10]),
            harness: HarnessRef {
                kind: harness,
                agent: None,
            },
            label: format!("a{n}"),
            kind: AccountKind::Subscription,
            auth,
            identity: None,
            is_default: default,
        }
    }

    #[test]
    fn uses_accounts_up_in_order_and_skips_what_cannot_run() {
        let claude = HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        };
        let a = acct(1, HarnessKind::Claude, false, AuthState::SignedIn);
        let zero = acct(0, HarnessKind::Claude, true, AuthState::SignedIn);
        let b = acct(2, HarnessKind::Claude, false, AuthState::Expired);
        let c = acct(3, HarnessKind::Claude, false, AuthState::SignedIn);
        let codex = acct(4, HarnessKind::Codex, false, AuthState::SignedIn);
        let all = [a.clone(), zero.clone(), b.clone(), c.clone(), codex.clone()];
        let id = |x: &AccountInfo| x.account_id;
        let none = |_: AccountId| false;
        // Order is account 0, a, (b expired), c.
        assert_eq!(
            next_in_line(&all, &claude, id(&zero), false, none),
            Some(id(&a))
        );
        assert_eq!(
            next_in_line(&all, &claude, id(&a), false, none),
            Some(id(&c))
        );
        // Wraps back to account 0 once the last is out.
        assert_eq!(
            next_in_line(&all, &claude, id(&c), false, none),
            Some(id(&zero))
        );
        // Limited accounts are skipped; nothing left → None.
        assert_eq!(
            next_in_line(&all, &claude, id(&zero), false, |x| x == id(&a)),
            Some(id(&c))
        );
        assert_eq!(
            next_in_line(&all, &claude, id(&zero), false, |x| x != id(&zero)),
            None
        );
        // Own login last: a, (b), c, then account 0.
        assert_eq!(
            next_in_line(&all, &claude, id(&c), true, none),
            Some(id(&zero))
        );
        assert_eq!(
            next_in_line(&all, &claude, id(&zero), true, none),
            Some(id(&a))
        );
        assert_eq!(first_added(&all, &claude, none), Some(id(&a)));
        assert_eq!(first_added(&all, &claude, |x| x == id(&a)), Some(id(&c)));
        // Every added account is out: the own login takes it.
        assert_eq!(first_added(&all, &claude, |x| x != id(&zero)), None);
        // Never another harness's account.
        assert_eq!(
            next_in_line(&[zero.clone(), codex], &claude, id(&zero), false, none),
            None
        );
    }
}
