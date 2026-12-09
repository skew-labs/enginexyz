//! Reading accounts and deciding who signed.
//!
//! `load`, `load_ref`, `load_init`, and `load_init_or` are the sole places the program turns account bytes into typed
//! references. Every loader ties the returned reference lifetime to the `AccountView`, verifies ownership, size,
//! alignment, and discriminator, and enforces `is_writable()` + `data_ptr()` provenance for mutable
//! references. Combined with `check_no_program_alias` at `process_instruction`, duplicate caller accounts cannot alias
//! `&mut T` across any instruction path (docs/ARCHITECTURE.md, "Zero-copy").

use super::*;

#[inline(always)]
pub(crate) fn load<'a, T>(
    a: &'a AccountView,
    pid: &Address,
    disc: u64,
    size: usize,
) -> Result<&'a mut T, ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < size {
        return Err(err(E::BadAccount));
    }
    // Derive *mut T directly from raw RuntimeAccount pointer (`data_ptr()`), avoiding any intermediate
    // `&[u8]` SharedReadOnly retag (Stacked/Tree Borrows provenance safe). Aliasing is ruled out by
    // `check_no_program_alias` at entrypoint + `is_writable()` enforcement here.
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<T>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != disc {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(p as *mut T) })
}

#[inline(always)]
pub(crate) fn load_ref<'a, T>(
    a: &'a AccountView,
    pid: &Address,
    disc: u64,
    size: usize,
) -> Result<&'a T, ProgramError> {
    if !a.owned_by(pid) || a.data_len() < size {
        return Err(err(E::BadAccount));
    }
    let data = unsafe { a.borrow_unchecked() };
    let p = data.as_ptr();
    if (p as usize) & (core::mem::align_of::<T>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != disc {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &*(p as *const T) })
}

#[inline(always)]
pub(crate) fn load_init<'a, T>(
    a: &'a AccountView,
    pid: &Address,
    size: usize,
) -> Result<&'a mut T, ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < size {
        return Err(err(E::BadAccount));
    }
    // Derive *mut T directly from raw RuntimeAccount pointer (`data_ptr()`), avoiding any intermediate
    // `&[u8]` SharedReadOnly retag (Stacked/Tree Borrows provenance safe). Aliasing is ruled out by
    // `check_no_program_alias` at entrypoint + `is_writable()` enforcement here.
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<T>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != 0 {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(p as *mut T) })
}

#[inline(always)]
pub(crate) fn load_init_or<'a, T>(
    a: &'a AccountView,
    pid: &Address,
    disc: u64,
    size: usize,
) -> Result<&'a mut T, ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < size {
        return Err(err(E::BadAccount));
    }
    // Derive *mut T directly from raw RuntimeAccount pointer (`data_ptr()`), avoiding any intermediate
    // `&[u8]` SharedReadOnly retag (Stacked/Tree Borrows provenance safe). Aliasing is ruled out by
    // `check_no_program_alias` at entrypoint + `is_writable()` enforcement here.
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<T>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    let d = unsafe { *(p as *const u64) };
    if d != 0 && d != disc {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(p as *mut T) })
}

/// Entrypoint anti-aliasing barrier: rejects any duplicate program-owned account when at least one view is writable.
#[inline(always)]
pub(crate) fn check_no_program_alias(pid: &Address, accs: &[AccountView]) -> ProgramResult {
    let n = accs.len();
    for i in 0..n {
        let ai = &accs[i];
        if ai.is_writable() && ai.owned_by(pid) {
            let ki = ai.address();
            for j in 0..n {
                if j != i && accs[j].address() == ki {
                    return Err(err(E::BadAccount));
                }
            }
        }
    }
    Ok(())
}

#[inline(always)]
pub(crate) fn is_fast_disc(d: u64) -> bool {
    d == DISC_FAST || d == DISC_FAST_LEASE || d == DISC_FAST_QUORUM
}

#[inline(always)]
pub(crate) fn load_fast<'a>(a: &'a AccountView, pid: &Address) -> Result<&'a mut FastBook, ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < FAST_SIZE {
        return Err(err(E::BadAccount));
    }
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<FastBook>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if !is_fast_disc(unsafe { *(p as *const u64) }) {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(p as *mut FastBook) })
}

#[inline(always)]
pub(crate) fn load_fast_ref<'a>(a: &'a AccountView, pid: &Address) -> Result<&'a FastBook, ProgramError> {
    if !a.owned_by(pid) || a.data_len() < FAST_SIZE {
        return Err(err(E::BadAccount));
    }
    let data = unsafe { a.borrow_unchecked() };
    let p = data.as_ptr();
    if (p as usize) & (core::mem::align_of::<FastBook>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if !is_fast_disc(unsafe { *(p as *const u64) }) {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &*(p as *const FastBook) })
}

#[inline(always)]
pub(crate) fn disc_of(a: &AccountView) -> u64 {
    if a.data_len() < 8 {
        return 0;
    }
    unsafe { *(a.borrow_unchecked().as_ptr() as *const u64) }
}

#[inline(always)]
pub(crate) fn key(a: &AccountView) -> Key {
    a.address().to_bytes()
}

pub(crate) fn rd64(d: &[u8], o: usize) -> Result<u64, ProgramError> {
    d.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or(err(E::BadData))
}

/// The admin a pool / vault is created with: the creating signer, or (data) a Multisig account that is among the accounts.
pub(crate) fn admin_key(
    pid: &Address,
    a: &[AccountView],
    signer: &Key,
    wanted: Option<&[u8]>,
) -> Result<Key, ProgramError> {
    let Some(w) = wanted else { return Ok(*signer) };
    let mut k = [0u8; 32];
    k.copy_from_slice(w);
    if k == *signer {
        return Ok(k);
    }
    let x = a.iter().find(|x| key(x) == k).ok_or(err(E::BadAccount))?;
    load_ref::<Multisig>(x, pid, DISC_MULTISIG, MULTISIG_SIZE)?;
    Ok(k)
}

/// Admin authorization: a signer equal to `admin`, or `admin` is a Multisig account (passed) and at least m of
/// its distinct keys signed.
/// A signature counts only from an account the program doesn't own. Program-owned accounts (vaults, multisigs, users, ...) are
/// created from keypairs, so whoever kept such a keypair could otherwise sign as that account: as a vault sub-account's
/// authority, or as a multisig acting alone.
#[inline(always)]
pub(crate) fn sg(pid: &Address, x: &AccountView) -> bool {
    x.is_signer() && !x.owned_by(pid)
}

pub(crate) fn auth(pid: &Address, admin: &Key, a: &[AccountView]) -> bool {
    if a.iter().any(|x| sg(pid, x) && key(x) == *admin) {
        return true;
    }
    let Some(ms) = a.iter().find(|x| key(x) == *admin) else { return false };
    let Ok(ms) = load_ref::<Multisig>(ms, pid, DISC_MULTISIG, MULTISIG_SIZE) else { return false };
    let mut got = 0u8;
    let mut cnt = 0u64;
    for x in a {
        if !sg(pid, x) {
            continue;
        }
        let k = key(x);
        for i in 0..(ms.n as usize).min(8) {
            if ms.keys[i] == k && got & (1 << i) == 0 {
                got |= 1 << i;
                cnt += 1;
            }
        }
    }
    cnt >= ms.m
}

/// `admin` is a Multisig account (passed) and at least one of its keys signed.
pub(crate) fn any_member(pid: &Address, admin: &Key, a: &[AccountView]) -> bool {
    let Some(ms) = a.iter().find(|x| key(x) == *admin) else { return false };
    let Ok(ms) = load_ref::<Multisig>(ms, pid, DISC_MULTISIG, MULTISIG_SIZE) else { return false };
    a.iter().any(|x| {
        sg(pid, x) && {
            let k = key(x);
            (0..(ms.n as usize).min(8)).any(|i| ms.keys[i] == k)
        }
    })
}

/// Split-borrow a writable `User` account into disjoint `&mut User` ([0..USER_SIZE)) and optional trailing
/// `&mut UserExt` ([USER_SIZE..USER_EXT_SIZE)), both derived from the same `a.data_ptr()` so there is zero
/// overlapping mutable aliasing under Stacked/Tree Borrows.
#[inline(always)]
pub(crate) fn load_user_split<'a>(
    a: &'a AccountView,
    pid: &Address,
) -> Result<(&'a mut User, Option<&'a mut UserExt>), ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < USER_SIZE {
        return Err(err(E::BadAccount));
    }
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<User>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != DISC_USER {
        return Err(err(E::BadAccount));
    }
    // Fail closed on legacy single-16-pos instructions if this user holds any active UserPosExt (16..63) position.
    if oracle_hub::has_active_ext_pos(a) {
        return Err(err(E::BadAccount));
    }
    let u = unsafe { &mut *(p as *mut User) };
    let ext = if a.data_len() >= USER_EXT_SIZE {
        let ep = unsafe { p.add(USER_SIZE) };
        if (ep as usize) & (core::mem::align_of::<UserExt>() - 1) == 0
            && unsafe { *(ep as *const u64) } == USER_EXT_MAGIC
        {
            Some(unsafe { &mut *(ep as *mut UserExt) })
        } else {
            None
        }
    } else {
        None
    };
    Ok((u, ext))
}

/// Read-only view of a `User` account's optional trailing `UserExt` (returns `None` for legacy `USER_SIZE` accounts
/// or before `USER_EXT_MAGIC` is initialized).
#[inline(always)]
pub(crate) fn user_ext_ref<'a>(a: &'a AccountView, pid: &Address) -> Option<&'a UserExt> {
    if !a.owned_by(pid) || a.data_len() < USER_EXT_SIZE {
        return None;
    }
    let data = unsafe { a.borrow_unchecked() };
    let ep = unsafe { data.as_ptr().add(USER_SIZE) };
    if (ep as usize) & (core::mem::align_of::<UserExt>() - 1) != 0 {
        return None;
    }
    if unsafe { *(ep as *const u64) } != USER_EXT_MAGIC {
        return None;
    }
    Some(unsafe { &*(ep as *const UserExt) })
}

/// Mutable reference to the trailing `UserExt` region for initialization (caller ensures `a` is writable,
/// program-owned, `data_len >= USER_EXT_SIZE`, and no `&User` / `&mut User` alias is simultaneously live).
#[inline(always)]
pub(crate) fn user_ext_raw_mut<'a>(a: &'a AccountView, pid: &Address) -> Result<&'a mut UserExt, ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < USER_EXT_SIZE {
        return Err(err(E::BadAccount));
    }
    let ep = unsafe { (a.data_ptr() as *mut u8).add(USER_SIZE) };
    if (ep as usize) & (core::mem::align_of::<UserExt>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(ep as *mut UserExt) })
}
