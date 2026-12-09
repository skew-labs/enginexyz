// solator-guard: m-of-n, timelocked owner of the exchange program's upgrade authority. Runs the real SBF program and the real
// upgradeable loader in LiteSVM: an upgrade happens only for the approved bytes, after m approvals and the timelock.
use litesvm::LiteSVM;
use solana_account::Account;
use solana_address::Address;
use solana_clock::Clock;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;

const LOADER: Address = Address::from_str_const("BPFLoaderUpgradeab1e11111111111111111111111");
const RENT: Address = Address::from_str_const("SysvarRent111111111111111111111111111111111");
const CLOCK: Address = Address::from_str_const("SysvarC1ock11111111111111111111111111111111");
const GOV_SIZE: usize = 8 + 16 + 256 + 32 + 8 + 8 + 8 + 8 + 16 + 16 + 32 + 32 + 24 + 256;
const TL: u64 = 9000; // MIN_TIMELOCK
const WINDOW: u64 = 432_000;
const E_BAD_DATA: u32 = 1;
const E_BAD_ACCOUNT: u32 = 2;
const E_NOT_MEMBER: u32 = 3;
const E_PENDING: u32 = 4;
const E_TIMELOCK: u32 = 6;
const E_EXPIRED: u32 = 7;
const E_MISMATCH: u32 = 8;
const E_THRESHOLD: u32 = 9;

struct T {
    svm: LiteSVM,
    gid: Address,
    payer: Keypair,
    gov_kp: Keypair,
    gov: Address,
    auth: Address,
    bump: u8,
    program: Address,
    pd: Address,
    k: Vec<Keypair>,
    slot: u64,
    v2: Vec<u8>,
}
fn read(p: &str) -> Vec<u8> {
    [p.to_string(), format!("../{p}"), format!("{}/../{p}", env!("CARGO_MANIFEST_DIR"))]
        .iter()
        .find_map(|x| std::fs::read(x).ok())
        .unwrap_or_else(|| panic!("{p}"))
}
fn w(k: &Address) -> AccountMeta {
    AccountMeta::new(*k, false)
}
fn r(k: &Address) -> AccountMeta {
    AccountMeta::new_readonly(*k, false)
}
fn sg(k: &Keypair) -> AccountMeta {
    AccountMeta::new_readonly(k.pubkey(), true)
}
fn sha(b: &[u8]) -> [u8; 32] {
    solana_sha256_hasher::hash(b).to_bytes()
}

impl T {
    fn new(m: u8, n: u8) -> T {
        let mut svm = LiteSVM::new();
        let gid = Address::new_unique();
        svm.add_program(gid, &read("guard/target/deploy/solator_guard.so")).unwrap();
        let payer = Keypair::new();
        svm.airdrop(&payer.pubkey(), 100_000_000_000).unwrap();
        let k: Vec<Keypair> = (0..n)
            .map(|_| {
                let x = Keypair::new();
                svm.airdrop(&x.pubkey(), 1_000_000_000).unwrap();
                x
            })
            .collect();
        let gov_kp = Keypair::new();
        let gov = gov_kp.pubkey();
        svm.set_account(
            gov,
            Account { lamports: 10_000_000_000, data: vec![0; GOV_SIZE], owner: gid, executable: false, rent_epoch: 0 },
        )
        .unwrap();
        let (auth, bump) = Address::find_program_address(&[b"authority", gov.as_ref()], &gid);
        // the governed program: v1 = the noop program, deployed under the upgradeable loader with the Gov's PDA as its authority
        let program = Address::new_unique();
        let (pd, _) = Address::find_program_address(&[program.as_ref()], &LOADER);
        let v1 = read("audit/noop/target/deploy/noop.so");
        let v2 = read("guard/target/deploy/solator_guard.so");
        let mut d = vec![3u8, 0, 0, 0];
        d.extend_from_slice(&0u64.to_le_bytes());
        d.push(1);
        d.extend_from_slice(auth.as_ref());
        d.extend_from_slice(&v1);
        d.resize(45 + v2.len() + 1000, 0);
        svm.set_account(
            pd,
            Account { lamports: 10_000_000_000, data: d, owner: LOADER, executable: false, rent_epoch: 0 },
        )
        .unwrap();
        let mut p = vec![2u8, 0, 0, 0];
        p.extend_from_slice(pd.as_ref());
        svm.set_account(
            program,
            Account { lamports: 1_000_000_000, data: p, owner: LOADER, executable: true, rent_epoch: 0 },
        )
        .unwrap();
        let mut t = T { svm, gid, payer, gov_kp, gov, auth, bump, program, pd, k, slot: 100, v2 };
        t.at(100);
        let keys: Vec<Address> = t.k.iter().map(|x| x.pubkey()).collect();
        assert_eq!(t.init(m, n, TL, &keys), None, "init");
        t
    }
    fn at(&mut self, slot: u64) {
        self.slot = slot;
        self.svm.set_sysvar(&Clock {
            slot,
            epoch_start_timestamp: 0,
            epoch: 0,
            leader_schedule_epoch: 0,
            unix_timestamp: 1_800_000_000 + slot as i64 / 2,
        });
    }
    fn send(&mut self, accounts: Vec<AccountMeta>, data: Vec<u8>, signers: &[&Keypair]) -> Option<u32> {
        let ix = Instruction { program_id: self.gid, accounts, data };
        let cb = Instruction {
            program_id: Address::from_str_const("ComputeBudget111111111111111111111111111111"),
            accounts: vec![],
            data: {
                let mut d = vec![2u8];
                d.extend_from_slice(&1_400_000u32.to_le_bytes());
                d
            },
        };
        let mut s: Vec<&Keypair> = vec![&self.payer];
        s.extend_from_slice(signers);
        let tx =
            Transaction::new_signed_with_payer(&[cb, ix], Some(&self.payer.pubkey()), &s, self.svm.latest_blockhash());
        let res = self.svm.send_transaction(tx);
        self.svm.expire_blockhash();
        match res {
            Ok(_) => None,
            Err(f) => {
                let s = format!("{:?}", f.err);
                Some(
                    s.split("Custom(")
                        .nth(1)
                        .and_then(|x| x.split(')').next())
                        .and_then(|x| x.parse().ok())
                        .unwrap_or_else(|| {
                            eprintln!("{s}\n{}", f.meta.logs.join("\n"));
                            u32::MAX
                        }),
                )
            }
        }
    }
    fn init_on(&mut self, gov: &Keypair, m: u8, n: u8, tl: u64, keys: &[Address]) -> Option<u32> {
        let mut d = vec![0u8, m, n];
        d.extend_from_slice(&tl.to_le_bytes());
        d.extend_from_slice(self.program.as_ref());
        for k in keys {
            d.extend_from_slice(k.as_ref());
        }
        let p = self.payer.insecure_clone();
        self.send(vec![sg(&p), AccountMeta::new(gov.pubkey(), true)], d, &[gov])
    }
    fn init(&mut self, m: u8, n: u8, tl: u64, keys: &[Address]) -> Option<u32> {
        let g = self.gov_kp.insecure_clone();
        self.init_on(&g, m, n, tl, keys)
    }
    fn fresh_gov(&mut self) -> Keypair {
        let g = Keypair::new();
        self.svm
            .set_account(
                g.pubkey(),
                Account {
                    lamports: 10_000_000_000,
                    data: vec![0; GOV_SIZE],
                    owner: self.gid,
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
        g
    }
    /// a loader Buffer holding `elf`, with `authority`
    fn buffer(&mut self, elf: &[u8], authority: &Address) -> Address {
        let b = Address::new_unique();
        let mut d = vec![1u8, 0, 0, 0, 1];
        d.extend_from_slice(authority.as_ref());
        d.extend_from_slice(elf);
        self.svm
            .set_account(
                b,
                Account { lamports: 3_000_000_000, data: d, owner: LOADER, executable: false, rent_epoch: 0 },
            )
            .unwrap();
        b
    }
    fn propose_upgrade(&mut self, i: usize, buf: &Address) -> Option<u32> {
        let k = self.k[i].insecure_clone();
        let g = self.gov;
        self.send(vec![sg(&k), w(&g), r(buf)], vec![1, 1], &[&k])
    }
    fn propose_raw(&mut self, k: &Keypair, data: Vec<u8>) -> Option<u32> {
        let g = self.gov;
        self.send(vec![sg(k), w(&g)], data, &[k])
    }
    fn approve_kind(&mut self, k: &Keypair, nonce: u64, kind: u8, hash: &[u8; 32]) -> Option<u32> {
        let g = self.gov;
        let mut d = vec![2u8];
        d.extend_from_slice(&nonce.to_le_bytes());
        d.push(kind);
        d.extend_from_slice(hash);
        self.send(vec![sg(k), w(&g)], d, &[k])
    }
    fn approve_as(&mut self, k: &Keypair, nonce: u64, hash: &[u8; 32]) -> Option<u32> {
        let kind = self.kind() as u8;
        self.approve_kind(k, nonce, kind, hash)
    }
    fn reclaim(&mut self, buf: &Address, to: &Address, who: &[usize]) -> Option<u32> {
        let ks: Vec<Keypair> = who.iter().map(|&i| self.k[i].insecure_clone()).collect();
        let (g, au) = (self.gov, self.auth);
        let mut a = vec![w(&g), r(&au), w(buf), w(to), r(&LOADER)];
        a.extend(ks.iter().map(sg));
        let s: Vec<&Keypair> = ks.iter().collect();
        self.send(a, vec![5], &s)
    }
    fn approve(&mut self, i: usize, nonce: u64, hash: &[u8; 32]) -> Option<u32> {
        let k = self.k[i].insecure_clone();
        self.approve_as(&k, nonce, hash)
    }
    fn cancel(&mut self, who: &[usize]) -> Option<u32> {
        let ks: Vec<Keypair> = who.iter().map(|&i| self.k[i].insecure_clone()).collect();
        let g = self.gov;
        let mut a = vec![w(&g)];
        a.extend(ks.iter().map(sg));
        let s: Vec<&Keypair> = ks.iter().collect();
        self.send(a, vec![3], &s)
    }
    fn exec_upgrade(&mut self, buf: &Address, spill: &Address) -> Option<u32> {
        let (g, au, pd, p) = (self.gov, self.auth, self.pd, self.program);
        self.send(vec![w(&g), r(&au), w(&pd), w(&p), w(buf), w(spill), r(&RENT), r(&CLOCK), r(&LOADER)], vec![4], &[])
    }
    fn exec_plain(&mut self) -> Option<u32> {
        let (g, au) = (self.gov, self.auth);
        self.send(vec![w(&g), r(&au)], vec![4], &[])
    }
    fn exec_handover(&mut self, to: &Address) -> Option<u32> {
        let (g, au, pd) = (self.gov, self.auth, self.pd);
        self.send(vec![w(&g), r(&au), w(&pd), r(to), r(&LOADER)], vec![4], &[])
    }
    fn gov_u64(&self, off: usize) -> u64 {
        u64::from_le_bytes(self.svm.get_account(&self.gov).unwrap().data[off..off + 8].try_into().unwrap())
    }
    fn nonce(&self) -> u64 {
        self.gov_u64(328)
    }
    fn kind(&self) -> u64 {
        self.gov_u64(336)
    }
    fn eta(&self) -> u64 {
        self.gov_u64(360)
    }
    fn deployed(&self) -> Vec<u8> {
        self.svm.get_account(&self.pd).unwrap().data[45..].to_vec()
    }
    fn pd_authority(&self) -> Vec<u8> {
        self.svm.get_account(&self.pd).unwrap().data[13..45].to_vec()
    }
}
fn members(kind_first: bool, m: u8, n: u8, tl: u64, keys: &[Address]) -> Vec<u8> {
    let mut d = if kind_first { vec![1u8, 2] } else { vec![] };
    d.push(m);
    d.push(n);
    d.extend_from_slice(&tl.to_le_bytes());
    for k in keys {
        d.extend_from_slice(k.as_ref());
    }
    d
}

#[test]
fn upgrade_needs_m_approvals_the_timelock_and_the_approved_bytes() {
    let mut t = T::new(2, 3);
    let v2 = t.v2.clone();
    let h = sha(&v2);
    let auth = t.auth;
    let buf = t.buffer(&v2, &auth);
    let spill0 = t.k[0].pubkey();
    let outsider = Keypair::new();
    t.svm.airdrop(&outsider.pubkey(), 1_000_000_000).unwrap();
    assert_eq!(t.propose_raw(&outsider, vec![1, 3, 9]), Some(E_NOT_MEMBER), "only members propose");
    assert_eq!(t.propose_upgrade(0, &buf), None);
    assert_eq!((t.kind(), t.eta()), (1, 0), "one approval of two: the timelock has not started");
    assert_eq!(t.exec_upgrade(&buf, &spill0), Some(E_TIMELOCK));
    assert_eq!(t.approve_as(&outsider, 1, &h), Some(E_NOT_MEMBER));
    assert_eq!(t.approve(1, 1, &[9; 32]), Some(E_MISMATCH), "an approval names the hash it checked");
    assert_eq!(t.approve(1, 7, &h), Some(E_MISMATCH), "and the proposal number");
    assert_eq!(t.approve(0, 1, &h), None, "the proposer approving again adds nothing");
    assert_eq!(t.eta(), 0);
    t.at(500);
    assert_eq!(t.approve(1, 1, &h), None);
    assert_eq!(t.eta(), 500 + TL, "timelock runs from the m-th approval");
    t.at(500 + TL - 1);
    assert_eq!(t.exec_upgrade(&buf, &spill0), Some(E_TIMELOCK));
    t.at(500 + TL);
    let thief = Address::new_unique();
    assert_eq!(
        t.exec_upgrade(&buf, &thief),
        Some(E_BAD_ACCOUNT),
        "the buffer's rent goes to the proposer, not to whoever executes"
    );
    let other = t.buffer(&[1, 2, 3, 4], &auth);
    assert_eq!(t.exec_upgrade(&other, &spill0), Some(E_BAD_ACCOUNT), "only the approved buffer");
    let before = t.svm.get_account(&spill0).unwrap().lamports;
    assert_eq!(t.exec_upgrade(&buf, &spill0), None, "anyone executes after the timelock");
    assert_eq!(&t.deployed()[..v2.len()], &v2[..], "the program is now exactly the approved bytes");
    assert_eq!(t.pd_authority(), auth.as_ref().to_vec(), "authority stays with the Gov");
    assert!(t.svm.get_account(&spill0).unwrap().lamports > before, "buffer rent returned to the proposer");
    assert_eq!((t.kind(), t.nonce()), (0, 2));
    assert_eq!(t.exec_upgrade(&buf, &spill0), Some(5), "nothing pending any more");
}
#[test]
fn a_buffer_someone_can_still_write_to_is_refused() {
    let mut t = T::new(2, 3);
    let v2 = t.v2.clone();
    let mine = t.k[0].pubkey();
    let buf = t.buffer(&v2, &mine); // authority = a member's own key: it could rewrite the bytes after approval
    assert_eq!(t.propose_upgrade(0, &buf), Some(E_BAD_ACCOUNT));
    let fake = Address::new_unique();
    let mut d = vec![1u8, 0, 0, 0, 1];
    d.extend_from_slice(t.auth.as_ref());
    d.extend_from_slice(&v2);
    t.svm
        .set_account(fake, Account { lamports: 1_000_000_000, data: d, owner: t.gid, executable: false, rent_epoch: 0 })
        .unwrap(); // not a loader account
    assert_eq!(t.propose_upgrade(0, &fake), Some(E_BAD_ACCOUNT));
}
#[test]
fn one_key_is_never_enough_and_timelocks_have_a_floor() {
    let mut t = T::new(2, 3);
    let keys: Vec<Address> = t.k.iter().map(|x| x.pubkey()).collect();
    let g = t.fresh_gov();
    assert_eq!(t.init_on(&g, 1, 3, TL, &keys), Some(E_THRESHOLD), "1 of 3 refused");
    let g = t.fresh_gov();
    assert_eq!(t.init_on(&g, 2, 3, TL - 1, &keys), Some(E_BAD_DATA), "timelock below the floor");
    let g = t.fresh_gov();
    assert_eq!(t.init_on(&g, 2, 3, TL, &[keys[0], keys[1], keys[0]]), Some(E_BAD_DATA), "duplicate member");
    let g = t.gov_kp.insecure_clone();
    assert_eq!(t.init_on(&g, 2, 3, TL, &keys), Some(E_BAD_ACCOUNT), "a Gov can't be initialised twice");
    // front-running: a fresh Gov account can't be initialised by someone who doesn't hold its key
    let g = t.fresh_gov();
    let p = t.payer.insecure_clone();
    let mut d = vec![0u8, 2, 3];
    d.extend_from_slice(&TL.to_le_bytes());
    d.extend_from_slice(t.program.as_ref());
    for k in &keys {
        d.extend_from_slice(k.as_ref());
    }
    assert_eq!(
        t.send(vec![sg(&p), w(&g.pubkey())], d, &[]),
        Some(E_BAD_DATA),
        "init needs the Gov account's own signature"
    );
    assert_eq!(t.init_on(&g, 2, 3, TL, &keys), None, "its owner still can");
    assert_eq!(
        t.svm.get_account(&g.pubkey()).unwrap().data[320],
        Address::find_program_address(&[b"authority", g.pubkey().as_ref()], &t.gid).1,
        "canonical bump stored"
    );
    // with m = 2 a single compromised member can propose but nothing ever becomes executable
    let v2 = t.v2.clone();
    let auth = t.auth;
    let buf = t.buffer(&v2, &auth);
    let s = t.k[2].pubkey();
    assert_eq!(t.propose_upgrade(2, &buf), None);
    t.at(100 + 3 * TL);
    assert_eq!(t.exec_upgrade(&buf, &s), Some(E_TIMELOCK));
    assert_eq!(t.deployed()[..4], read("audit/noop/target/deploy/noop.so")[..4]);
}
#[test]
fn one_proposal_at_a_time_cancel_and_expiry() {
    let mut t = T::new(2, 3);
    let v2 = t.v2.clone();
    let h = sha(&v2);
    let auth = t.auth;
    let buf = t.buffer(&v2, &auth);
    let s0 = t.k[0].pubkey();
    assert_eq!(t.propose_upgrade(0, &buf), None);
    assert_eq!(t.propose_upgrade(1, &buf), Some(E_PENDING), "a pending proposal can't be replaced under the approvers");
    assert_eq!(t.cancel(&[1]), Some(E_NOT_MEMBER), "one other member can't cancel");
    assert_eq!(t.cancel(&[1, 2]), None, "m members can");
    assert_eq!(t.nonce(), 2);
    assert_eq!(t.propose_upgrade(0, &buf), None);
    assert_eq!(
        t.approve(1, 1, &h),
        Some(E_MISMATCH),
        "an approval signed for the cancelled proposal does not carry over"
    );
    assert_eq!(t.cancel(&[0]), None, "the proposer can withdraw its own");
    assert_eq!(t.propose_upgrade(0, &buf), None);
    assert_eq!(t.approve(1, 3, &h), None);
    let exp = 100 + 2 * TL + WINDOW;
    t.at(exp + 1);
    assert_eq!(t.exec_upgrade(&buf, &s0), Some(E_EXPIRED), "an old approved proposal can't be executed long after");
    assert_eq!(t.approve(2, 3, &h), Some(E_EXPIRED));
    assert_eq!(t.cancel(&[]), None, "anyone clears an expired proposal");
}
#[test]
fn members_change_through_the_same_path() {
    let mut t = T::new(2, 3);
    let nk = Keypair::new();
    t.svm.airdrop(&nk.pubkey(), 1_000_000_000).unwrap();
    let keys = [t.k[0].pubkey(), t.k[1].pubkey(), nk.pubkey()]; // replace member 2
    let d = members(true, 2, 3, TL * 2, &keys);
    let h = sha(&d[2..]);
    let k0 = t.k[0].insecure_clone();
    assert_eq!(t.propose_raw(&k0, members(true, 1, 3, TL, &keys)), Some(E_THRESHOLD), "can't be weakened to one key");
    assert_eq!(t.propose_raw(&k0, d), None);
    assert_eq!(t.exec_plain(), Some(E_TIMELOCK));
    assert_eq!(t.approve(1, 1, &h), None);
    t.at(100 + TL);
    assert_eq!(t.exec_plain(), None);
    let old = t.k[2].insecure_clone();
    let v2 = t.v2.clone();
    let auth = t.auth;
    let buf = t.buffer(&v2, &auth);
    assert_eq!(
        t.send(vec![sg(&old), w(&t.gov.clone()), r(&buf)], vec![1, 1], &[&old]),
        Some(E_NOT_MEMBER),
        "the removed member is out"
    );
    assert_eq!(t.send(vec![sg(&nk), w(&t.gov.clone()), r(&buf)], vec![1, 1], &[&nk]), None, "the new one is in");
    assert_eq!(t.gov_u64(312), TL * 2, "new timelock");
}
#[test]
fn hand_over_is_timelocked_and_never_to_nobody() {
    let mut t = T::new(2, 3);
    let to = Address::new_unique();
    let k0 = t.k[0].insecure_clone();
    let mut z = vec![1u8, 3];
    z.extend_from_slice(&[0; 32]);
    assert_eq!(t.propose_raw(&k0, z), Some(E_BAD_DATA), "no authority = frozen program: refused");
    let mut d = vec![1u8, 3];
    d.extend_from_slice(to.as_ref());
    assert_eq!(t.propose_raw(&k0, d), None);
    let hh = sha(&[b"solator-guard:hand-over".as_slice(), to.as_ref()].concat());
    assert_eq!(t.approve(2, 1, &to.to_bytes()), Some(E_MISMATCH), "the hand-over digest is not the bare key");
    assert_eq!(t.approve(2, 1, &hh), None);
    assert_eq!(t.exec_handover(&to), Some(E_TIMELOCK));
    t.at(100 + TL);
    let wrong = Address::new_unique();
    assert_eq!(t.exec_handover(&wrong), Some(E_BAD_ACCOUNT));
    assert_eq!(t.exec_handover(&to), None);
    assert_eq!(t.pd_authority(), to.as_ref().to_vec());
}

/// Review A-1: a member proposes a hand-over whose target is sha256(build) and asks the others to "approve build H".
#[test]
fn an_upgrade_approval_cannot_land_on_a_hand_over() {
    let mut t = T::new(2, 3);
    let v2 = t.v2.clone();
    let h = sha(&v2);
    let k0 = t.k[0].insecure_clone();
    let k1 = t.k[1].insecure_clone();
    let mut d = vec![1u8, 3];
    d.extend_from_slice(&h);
    assert_eq!(t.propose_raw(&k0, d), None);
    assert_eq!(
        t.approve_kind(&k1, 1, 1, &h),
        Some(E_MISMATCH),
        "approving 'upgrade to H' does not approve a hand-over"
    );
    assert_eq!(t.approve_kind(&k1, 1, 3, &h), Some(E_MISMATCH), "and the hand-over digest is not H either");
    assert_eq!(t.eta(), 0);
}
/// Review A-5: a buffer left over from a cancelled proposal is closed by m members; the pending one can't be pulled away.
#[test]
fn leftover_buffers_are_reclaimed_by_m_members() {
    let mut t = T::new(2, 3);
    let v2 = t.v2.clone();
    let auth = t.auth;
    let buf = t.buffer(&v2, &auth);
    let to = t.k[1].pubkey();
    assert_eq!(t.propose_upgrade(0, &buf), None);
    assert_eq!(t.reclaim(&buf, &to, &[1, 2]), Some(E_PENDING), "not while it is the pending proposal's buffer");
    assert_eq!(t.cancel(&[0]), None);
    assert_eq!(t.reclaim(&buf, &to, &[1]), Some(E_NOT_MEMBER), "one member is not enough");
    let before = t.svm.get_account(&to).unwrap().lamports;
    assert_eq!(t.reclaim(&buf, &to, &[1, 2]), None);
    assert_eq!(t.svm.get_account(&to).unwrap().lamports, before + 3_000_000_000, "rent back");
    let (pd, a2) = (t.pd, t.k[2].pubkey());
    assert!(t.reclaim(&pd, &a2, &[1, 2]).is_some(), "the program's own data account can never be closed this way");
    assert_eq!(&t.deployed()[..4], &read("audit/noop/target/deploy/noop.so")[..4]);
}
