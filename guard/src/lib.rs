//! solator-guard: the program's upgrade authority is a PDA of this program, and it only signs what m of n members
//! approved, after a timelock, for exactly the bytes they approved.
//!
//! Why: with a single upgrade key, whoever reads that key file can replace the exchange program and take every vault.
//! Here an upgrade needs
//!   1. a buffer whose authority is already this program's PDA (so nobody can write to it any more),
//!   2. a proposal that records the sha256 of the buffer's bytes, computed on chain,
//!   3. approvals from m distinct members, each sent from its own machine / hardware wallet in its own transaction and each
//!      naming the proposal number and the hash it checked against its own build,
//!   4. the timelock, counted from the moment the m-th approval landed (users see the pending upgrade and can leave),
//!   5. then anyone may execute; the rent of the buffer goes back to the proposer.
//! Changing the member set / threshold / timelock and handing the authority to another key go through the same path.
//! Size: an upgrade can't grow the program's data account. Keep headroom there (loader ExtendProgram, permissionless today) before
//! handing the authority over; if the loader ever requires the authority for that, hand over to a new Gov that can (kind 3).
//! Nothing here is on the trading path: the exchange program is not changed and does not call this program.
//!
//! Instructions (data[0]):
//!   0 init        accs: payer(s), gov(s, w, fresh, owned by this program)
//!                 data: m u8, n u8, timelock u64, program[32], keys[n*32]
//!   1 propose     accs: member(s), gov(w), [buffer]            data: kind u8, then
//!                   kind 1 upgrade:   (buffer account passed; nothing else)
//!                   kind 2 members:   m u8, n u8, timelock u64, keys[n*32]
//!                   kind 3 hand-over: new authority[32]
//!   2 approve     accs: member(s), gov(w)                      data: nonce u64, kind u8, hash[32]
//!   3 cancel      accs: gov(w), signers...                     (the proposer alone, or m members; anyone once expired)
//!   5 reclaim     accs: gov(w), authority pda, buffer(w), recipient(w), loader, m member signers   (a buffer that is not pending)
//!   4 execute     accs: gov(w), authority pda, then
//!                   kind 1: programdata(w), program(w), buffer(w), spill(w) = proposer, rent, clock, loader
//!                   kind 2: -
//!                   kind 3: programdata(w), new authority, loader
#![cfg_attr(target_os = "solana", no_std)]
use pinocchio::cpi::{invoke_signed, Seed, Signer};
use pinocchio::instruction::{InstructionAccount, InstructionView};
use pinocchio::{
    error::ProgramError,
    sysvars::{clock::Clock, Sysvar},
    AccountView, Address, ProgramResult,
};

#[cfg(target_os = "solana")]
mod entry {
    use super::*;
    pinocchio::program_entrypoint!(process_instruction);
    pinocchio::no_allocator!();
    pinocchio::nostd_panic_handler!();
}

pub type Key = [u8; 32];
pub const MAX_MEMBERS: usize = 8;
/// Shortest timelock a Gov can be created or reconfigured with (slots). Mainnet slots are 200 ms: 9000 = 30 minutes.
pub const MIN_TIMELOCK: u64 = 9000;
/// A proposal that has not been executed this long after it was made is void (slots, on top of twice its timelock).
pub const PROPOSAL_WINDOW: u64 = 432_000;
pub const DISC_GOV: u64 = 0x534f4c47_4f560001; // "SOLGOV" v1
/// BPFLoaderUpgradeab1e11111111111111111111111
pub const LOADER: Key = [
    2, 168, 246, 145, 78, 136, 161, 176, 226, 16, 21, 62, 247, 99, 174, 43, 0, 194, 185, 61, 22, 193, 36, 210, 192, 83,
    122, 16, 4, 128, 0, 0,
];
const BUFFER_META: usize = 37; // tag u32 = 1, Option<authority> (1 + 32)
const PROGRAMDATA_META: usize = 45; // tag u32 = 3, slot u64, Option<authority> (1 + 32)

pub const KIND_UPGRADE: u64 = 1;
pub const KIND_MEMBERS: u64 = 2;
pub const KIND_HANDOVER: u64 = 3;

#[repr(u32)]
pub enum E {
    BadData = 1,
    BadAccount,
    NotMember,
    Pending,
    NoProposal,
    Timelock,
    Expired,
    Mismatch,
    Threshold,
}
fn err(e: E) -> ProgramError {
    ProgramError::Custom(e as u32)
}

#[repr(C)]
pub struct Gov {
    pub disc: u64,
    pub m: u64,
    pub n: u64,
    pub keys: [Key; MAX_MEMBERS],
    /// the governed program, the slots between the m-th approval and execution, the bump of the authority PDA
    pub program: Key,
    pub timelock: u64,
    pub bump: u64,
    /// number of the next / current proposal (approvals name it)
    pub nonce: u64,
    // ---- the one pending proposal (kind 0 = none) ----
    pub kind: u64,
    /// bit i = keys[i] approved; index of the proposer (buffer rent returns to it; it may cancel alone)
    pub approvals: u64,
    pub proposer: u64,
    /// earliest execution slot (0 until m approvals), last slot the proposal can be executed
    pub eta: u64,
    pub expires: u64,
    /// upgrade: the buffer; hand-over: the new authority
    pub target: Key,
    /// upgrade: sha256 of the buffer's program bytes; members: sha256 of the new settings; hand-over: sha256(tag, new authority)
    pub hash: Key,
    pub new_m: u64,
    pub new_n: u64,
    pub new_timelock: u64,
    pub new_keys: [Key; MAX_MEMBERS],
}
pub const GOV_SIZE: usize = core::mem::size_of::<Gov>();

#[cfg(target_os = "solana")]
use solana_define_syscall::definitions::sol_sha256;
#[allow(unused_variables)]
fn sha256(parts: &[&[u8]]) -> Key {
    let out = [0u8; 32];
    #[cfg(target_os = "solana")]
    unsafe {
        sol_sha256(parts.as_ptr() as *const u8, parts.len() as u64, out.as_mut_ptr());
    }
    out
}
fn key(a: &AccountView) -> Key {
    a.address().to_bytes()
}
fn check_no_gov_alias(pid: &Address, accs: &[AccountView]) -> ProgramResult {
    let n = accs.len();
    for i in 0..n {
        if accs[i].is_writable() && accs[i].owned_by(pid) {
            let ki = accs[i].address();
            for j in 0..n {
                if j != i && accs[j].address() == ki {
                    return Err(err(E::BadAccount));
                }
            }
        }
    }
    Ok(())
}
fn gov<'a>(pid: &Address, a: &'a AccountView) -> Result<&'a mut Gov, ProgramError> {
    if !a.owned_by(pid) || a.data_len() < GOV_SIZE || !a.is_writable() {
        return Err(err(E::BadAccount));
    }
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<Gov>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != DISC_GOV {
        return Err(err(E::BadAccount));
    }
    Ok(unsafe { &mut *(p as *mut Gov) })
}
/// Index of the member that signed as `a`. A signature counts only from an account this program does not own.
fn member(pid: &Address, g: &Gov, a: &AccountView) -> Option<usize> {
    if !a.is_signer() || a.owned_by(pid) {
        return None;
    }
    let k = key(a);
    (0..(g.n as usize).min(MAX_MEMBERS)).find(|&i| g.keys[i] == k)
}
fn authority(pid: &Address, gk: &Key, bump: u8) -> Result<Address, ProgramError> {
    Address::create_program_address(&[b"authority", gk, &[bump]], pid).map_err(|_| err(E::BadAccount))
}
fn rd64(d: &[u8], o: usize) -> Result<u64, ProgramError> {
    d.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).ok_or(err(E::BadData))
}
/// m, n, timelock and n distinct non-zero keys from `d` = m u8, n u8, timelock u64, keys.
fn read_members(d: &[u8]) -> Result<(u64, u64, u64, [Key; MAX_MEMBERS]), ProgramError> {
    if d.len() < 10 {
        return Err(err(E::BadData));
    }
    let (m, n, tl) = (d[0] as usize, d[1] as usize, rd64(d, 2)?);
    if n == 0
        || n > MAX_MEMBERS
        || m == 0
        || m > n
        || d.len() != 10 + 32 * n
        || tl < MIN_TIMELOCK
        || tl > PROPOSAL_WINDOW
    {
        return Err(err(E::BadData));
    }
    // with three or more members one key alone must never be enough
    if n >= 3 && m < 2 {
        return Err(err(E::Threshold));
    }
    let mut keys = [[0u8; 32]; MAX_MEMBERS];
    for i in 0..n {
        keys[i].copy_from_slice(&d[10 + 32 * i..42 + 32 * i]);
        if keys[i] == [0; 32] {
            return Err(err(E::BadData));
        }
        for j in 0..i {
            if keys[j] == keys[i] {
                return Err(err(E::BadData));
            }
        }
    }
    Ok((m as u64, n as u64, tl, keys))
}
fn clear(g: &mut Gov) {
    g.kind = 0;
    g.approvals = 0;
    g.proposer = 0;
    g.eta = 0;
    g.expires = 0;
    g.target = [0; 32];
    g.hash = [0; 32];
    g.new_m = 0;
    g.new_n = 0;
    g.new_timelock = 0;
    g.new_keys = [[0; 32]; MAX_MEMBERS];
    g.nonce += 1;
}

pub fn process_instruction(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    check_no_gov_alias(pid, a)?;
    match d.first().copied() {
        Some(0) => init(pid, a, &d[1..]),
        Some(1) => propose(pid, a, &d[1..]),
        Some(2) => approve(pid, a, &d[1..]),
        Some(3) => cancel(pid, a),
        Some(4) => execute(pid, a),
        Some(5) => reclaim(pid, a),
        _ => Err(err(E::BadData)),
    }
}

fn init(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    // data: m u8, n u8, timelock u64, program[32], keys[n*32]. The Gov account signs its own initialisation (it is a fresh
    // keypair account): nobody else can initialise it between its creation and this instruction.
    if a.len() < 2 || d.len() < 42 || !a[0].is_signer() || !a[1].is_signer() {
        return Err(err(E::BadData));
    }
    let x = &a[1];
    if !x.owned_by(pid) || x.data_len() < GOV_SIZE || !x.is_writable() {
        return Err(err(E::BadAccount));
    }
    let p = x.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<Gov>() - 1) != 0 || unsafe { *(p as *const u64) } != 0 {
        return Err(err(E::BadAccount));
    }
    let g = unsafe { &mut *(p as *mut Gov) };
    let n = d[1] as usize;
    if n > MAX_MEMBERS || d.len() != 42 + 32 * n {
        return Err(err(E::BadData));
    }
    let mut buf = [0u8; 10 + 32 * MAX_MEMBERS];
    buf[..10].copy_from_slice(&d[..10]);
    buf[10..10 + 32 * n].copy_from_slice(&d[42..42 + 32 * n]);
    let (m, n, tl, keys) = read_members(&buf[..10 + 32 * n])?;
    g.program.copy_from_slice(&d[10..42]);
    if g.program == [0; 32] {
        return Err(err(E::BadData));
    }
    // the canonical bump, derived here: the authority is the address every tool computes with find_program_address
    let (_, bump) = Address::find_program_address(&[b"authority", &key(x)], pid);
    g.disc = DISC_GOV;
    g.m = m;
    g.n = n;
    g.keys = keys;
    g.timelock = tl;
    g.bump = bump as u64;
    g.nonce = 1;
    Ok(())
}

fn propose(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.is_empty() {
        return Err(err(E::BadData));
    }
    let g = gov(pid, &a[1])?;
    let who = member(pid, g, &a[0]).ok_or(err(E::NotMember))?;
    let slot = Clock::get()?.slot;
    if g.kind != 0 {
        if slot <= g.expires {
            return Err(err(E::Pending));
        }
        clear(g);
    }
    match d[0] as u64 {
        KIND_UPGRADE => {
            if a.len() < 3 || d.len() != 1 {
                return Err(err(E::BadData));
            }
            let b = &a[2];
            if b.owner().to_bytes() != LOADER || b.data_len() <= BUFFER_META {
                return Err(err(E::BadAccount));
            }
            let bd = unsafe { b.borrow_unchecked() };
            // a Buffer whose authority is already this Gov's PDA: from here on nobody can write to it
            let auth = authority(pid, &key(&a[1]), g.bump as u8)?;
            if bd[0..4] != [1, 0, 0, 0] || bd[4] != 1 || bd[5..37] != auth.to_bytes() {
                return Err(err(E::BadAccount));
            }
            g.target = key(b);
            g.hash = sha256(&[&bd[BUFFER_META..]]);
        }
        KIND_MEMBERS => {
            let (m, n, tl, keys) = read_members(&d[1..])?;
            g.new_m = m;
            g.new_n = n;
            g.new_timelock = tl;
            g.new_keys = keys;
            g.hash = sha256(&[&d[1..]]);
        }
        KIND_HANDOVER => {
            if d.len() != 33 {
                return Err(err(E::BadData));
            }
            g.target.copy_from_slice(&d[1..33]);
            if g.target == [0; 32] {
                return Err(err(E::BadData));
            } // never "no authority": that would freeze the program for good
            g.hash = sha256(&[b"solator-guard:hand-over", &g.target]); // never equal to a build hash someone checked
        }
        _ => return Err(err(E::BadData)),
    }
    g.kind = d[0] as u64;
    g.proposer = who as u64;
    g.approvals = 1 << who;
    g.eta = if g.m <= 1 { slot + g.timelock } else { 0 };
    g.expires = slot + 2 * g.timelock + PROPOSAL_WINDOW;
    Ok(())
}

fn approve(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.len() != 41 {
        return Err(err(E::BadData));
    }
    let g = gov(pid, &a[1])?;
    let who = member(pid, g, &a[0]).ok_or(err(E::NotMember))?;
    let slot = Clock::get()?.slot;
    if g.kind == 0 {
        return Err(err(E::NoProposal));
    }
    if slot > g.expires {
        return Err(err(E::Expired));
    }
    // the approver names the proposal number, its kind and the hash it checked: an approval can't land on a different
    // proposal, nor on a different kind of proposal that happens to carry the same 32 bytes
    if rd64(d, 0)? != g.nonce || d[8] as u64 != g.kind || d[9..41] != g.hash {
        return Err(err(E::Mismatch));
    }
    g.approvals |= 1 << who;
    if g.eta == 0 && (g.approvals.count_ones() as u64) >= g.m {
        g.eta = slot + g.timelock;
    }
    Ok(())
}

fn cancel(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.is_empty() {
        return Err(err(E::BadData));
    }
    let g = gov(pid, &a[0])?;
    if g.kind == 0 {
        return Err(err(E::NoProposal));
    }
    let slot = Clock::get()?.slot;
    if slot <= g.expires {
        let (mut got, mut cnt, mut proposer) = (0u64, 0u64, false);
        for x in a[1..].iter() {
            if let Some(i) = member(pid, g, x) {
                if got & (1 << i) == 0 {
                    got |= 1 << i;
                    cnt += 1;
                    if i as u64 == g.proposer {
                        proposer = true;
                    }
                }
            }
        }
        if !(proposer || cnt >= g.m) {
            return Err(err(E::NotMember));
        }
    }
    clear(g);
    Ok(())
}

/// Close a buffer the PDA owns that is not the pending proposal's (cancelled, expired or replaced uploads): its rent would
/// otherwise be stuck, since only the PDA can sign the loader's Close. Needs m members in the transaction.
/// accs: gov(w), authority pda, buffer(w), recipient(w), loader, member signers...
fn reclaim(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 6 {
        return Err(err(E::BadData));
    }
    let g = gov(pid, &a[0])?;
    let (mut got, mut cnt) = (0u64, 0u64);
    for x in a[5..].iter() {
        if let Some(i) = member(pid, g, x) {
            if got & (1 << i) == 0 {
                got |= 1 << i;
                cnt += 1;
            }
        }
    }
    if cnt < g.m {
        return Err(err(E::NotMember));
    }
    let slot = Clock::get()?.slot;
    if g.kind == KIND_UPGRADE && slot <= g.expires && key(&a[2]) == g.target {
        return Err(err(E::Pending));
    }
    let gk = key(&a[0]);
    let bump = [g.bump as u8];
    let auth = authority(pid, &gk, bump[0])?;
    let loader = Address::new_from_array(LOADER);
    if a[1].address() != &auth || a[4].address() != &loader || a[2].owner().to_bytes() != LOADER {
        return Err(err(E::BadAccount));
    }
    {
        let bd = unsafe { a[2].borrow_unchecked() };
        if bd.len() < BUFFER_META || bd[0..4] != [1, 0, 0, 0] {
            return Err(err(E::BadAccount));
        }
    } // a Buffer, never programdata
    let seeds = [Seed::from(b"authority".as_slice()), Seed::from(&gk), Seed::from(&bump)];
    let accts = [
        InstructionAccount::new(a[2].address(), true, false),
        InstructionAccount::new(a[3].address(), true, false),
        InstructionAccount::new(a[1].address(), false, true),
    ];
    let ix = InstructionView { program_id: &loader, data: &[5, 0, 0, 0], accounts: &accts };
    invoke_signed(&ix, &[&a[2], &a[3], &a[1]], &[Signer::from(&seeds)])
}

fn execute(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 2 {
        return Err(err(E::BadData));
    }
    let g = gov(pid, &a[0])?;
    let slot = Clock::get()?.slot;
    if g.kind == 0 {
        return Err(err(E::NoProposal));
    }
    if g.eta == 0 || slot < g.eta {
        return Err(err(E::Timelock));
    }
    if slot > g.expires {
        return Err(err(E::Expired));
    }
    // the threshold is checked again against the members as they are now
    if (g.approvals.count_ones() as u64) < g.m {
        return Err(err(E::Threshold));
    }
    let gk = key(&a[0]);
    let bump = [g.bump as u8];
    let auth = authority(pid, &gk, bump[0])?;
    if a[1].address() != &auth {
        return Err(err(E::BadAccount));
    }
    let seeds = [Seed::from(b"authority".as_slice()), Seed::from(&gk), Seed::from(&bump)];
    let loader = Address::new_from_array(LOADER);
    match g.kind {
        KIND_UPGRADE => {
            // gov, authority, programdata(w), program(w), buffer(w), spill(w), rent, clock, loader
            if a.len() < 9 {
                return Err(err(E::BadData));
            }
            if key(&a[3]) != g.program || key(&a[4]) != g.target || a[8].address() != &loader {
                return Err(err(E::BadAccount));
            }
            if key(&a[5]) != g.keys[(g.proposer as usize).min(MAX_MEMBERS - 1)] {
                return Err(err(E::BadAccount));
            } // buffer rent back to the proposer
              // the bytes are still the approved ones (they can't change while the PDA is the buffer's authority; checked anyway)
            {
                let bd = unsafe { a[4].borrow_unchecked() };
                if a[4].owner().to_bytes() != LOADER
                    || bd.len() <= BUFFER_META
                    || sha256(&[&bd[BUFFER_META..]]) != g.hash
                {
                    return Err(err(E::Mismatch));
                }
            }
            let accts = [
                InstructionAccount::new(a[2].address(), true, false),
                InstructionAccount::new(a[3].address(), true, false),
                InstructionAccount::new(a[4].address(), true, false),
                InstructionAccount::new(a[5].address(), true, false),
                InstructionAccount::readonly(a[6].address()),
                InstructionAccount::readonly(a[7].address()),
                InstructionAccount::new(a[1].address(), false, true),
            ];
            let ix = InstructionView { program_id: &loader, data: &[3, 0, 0, 0], accounts: &accts };
            invoke_signed(&ix, &[&a[2], &a[3], &a[4], &a[5], &a[6], &a[7], &a[1]], &[Signer::from(&seeds)])?;
        }
        KIND_MEMBERS => {
            g.m = g.new_m;
            g.n = g.new_n;
            g.timelock = g.new_timelock;
            g.keys = g.new_keys;
        }
        KIND_HANDOVER => {
            // gov, authority, programdata(w), new authority, loader
            if a.len() < 5 {
                return Err(err(E::BadData));
            }
            if key(&a[3]) != g.target || a[4].address() != &loader {
                return Err(err(E::BadAccount));
            }
            // the programdata account of the governed program, nothing else
            let pd = Address::find_program_address(&[&g.program], &loader).0;
            if a[2].address() != &pd {
                return Err(err(E::BadAccount));
            }
            let accts = [
                InstructionAccount::new(a[2].address(), true, false),
                InstructionAccount::new(a[1].address(), false, true),
                InstructionAccount::readonly(a[3].address()),
            ];
            let ix = InstructionView { program_id: &loader, data: &[4, 0, 0, 0], accounts: &accts };
            invoke_signed(&ix, &[&a[2], &a[1], &a[3]], &[Signer::from(&seeds)])?;
        }
        _ => return Err(err(E::BadData)),
    }
    let _ = PROGRAMDATA_META;
    clear(g);
    Ok(())
}
