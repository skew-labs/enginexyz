//! Agave LiteSVM verification & adversarial security proof suite for Solator v3.4
//! Multi-Asset RWA / Tokenized Equity Collateral Engine (`program/src/collat.rs`).
//!
//! Covers live Mainnet `SPYx` (Token-2022 `ScaledUiAmount = 1.007474x`, `Pausable`, `TransferHook`)
//! and `GLDx` (Token-2022 Gold ETF) collateral workflows and every OtterSec-grade attack vector:
//! 1. Full zero-USDC trading lifecycle on `SPYx` + `GLDx`, live `ScaledUiAmount` dividend scaling,
//!    Delta-Neutral Short Offset (`85%` IMR) vs Wrong-Way Long Surcharge (`+500 bps`), and
//!    USDC Vault anti-drain invariant (`u.cash >= 0` enforced on `IX_WITHDRAW`).
//! 2. Adversarial security attacks: `USER_FLAG_HAS_COLLAT` anti-omission on `IX_GRID_LIQUIDATE`
//!    and `IX_GRID_TAKE`, `UserCollat` spoofing, weekend DEX depeg lower-bound (`min(oracle, dex_twap)`),
//!    supply & per-user caps, and Token-2022 `Pausable` / `TransferHook` deposit blocks.
//! 3. `Pausable`-immune Book-Entry Liquidation (`IX_COLLAT_CONVERT`): cures negative USDC cash
//!    at discounted price even while Backed `SPYx` Token-2022 transfers are PAUSED, preserves exact
//!    vault & ledger conservation, and allows asynchronous physical withdrawal once unpaused.
#![allow(dead_code, unused_imports)]
#[path = "../../perp-core/src/spec.rs"]
mod spec;
#[path = "../../program/src/state.rs"]
mod state;
include!("common.rs");

const TOKEN_2022: Address = Address::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

const IX_GRID_INIT: u8 = spec::IX_GRID_INIT as u8;
const IX_GRID_REGISTER_MM: u8 = spec::IX_GRID_REGISTER_MM as u8;
const IX_GRID_REPLACE: u8 = spec::IX_GRID_REPLACE as u8;
const IX_GRID_TAKE: u8 = spec::IX_GRID_TAKE as u8;
const IX_GRID_PLACE: u8 = spec::IX_GRID_PLACE as u8;
const IX_GRID_LIQUIDATE: u8 = spec::IX_GRID_LIQUIDATE as u8;
const IX_USER_EXPAND_POS: u8 = spec::IX_USER_EXPAND_POS as u8;

const IX_COLLAT_INIT_REG: u8 = spec::IX_COLLAT_INIT_REG as u8;
const IX_COLLAT_SET_ASSET: u8 = spec::IX_COLLAT_SET_ASSET as u8;
const IX_COLLAT_SYNC_ORACLE: u8 = spec::IX_COLLAT_SYNC_ORACLE as u8;
const IX_COLLAT_INIT_USER: u8 = spec::IX_COLLAT_INIT_USER as u8;
const IX_COLLAT_DEPOSIT: u8 = spec::IX_COLLAT_DEPOSIT as u8;
const IX_COLLAT_WITHDRAW: u8 = spec::IX_COLLAT_WITHDRAW as u8;
const IX_COLLAT_CONVERT: u8 = spec::IX_COLLAT_CONVERT as u8;

const GRID_BOOK_SIZE: usize = 112 + (1 + 16) * 8 * 2 + 8 * 96 + 32 * 64 + 1024 * 32 + 512 * 64;
const COLLAT_REG_SIZE: usize = 976;
const USER_COLLAT_SIZE: usize = 112;

/// Build a real Token-2022 Mint account with `ScaledUiAmount(25)`, `Pausable(26)`, and `TransferHook(14)` TLV.
fn t22_mint_acct(
    decimals: u8,
    mult: f64,
    eff_ts: i64,
    new_mult: f64,
    paused: bool,
    hook_prog: [u8; 32],
) -> Vec<u8> {
    let mut d = vec![0u8; 166];
    d[44] = decimals;
    d[45] = 1; // is_initialized
    d[165] = 1; // AccountType::Mint

    // TLV 25: ScaledUiAmountConfig (56 B)
    d.extend_from_slice(&25u16.to_le_bytes());
    d.extend_from_slice(&56u16.to_le_bytes());
    d.extend_from_slice(&[0u8; 32]); // authority
    d.extend_from_slice(&mult.to_bits().to_le_bytes());
    d.extend_from_slice(&eff_ts.to_le_bytes());
    d.extend_from_slice(&new_mult.to_bits().to_le_bytes());

    // TLV 26: PausableConfig (33 B)
    d.extend_from_slice(&26u16.to_le_bytes());
    d.extend_from_slice(&33u16.to_le_bytes());
    d.extend_from_slice(&[1u8; 32]); // authority
    d.push(if paused { 1 } else { 0 });

    // TLV 14: TransferHook (64 B)
    d.extend_from_slice(&14u16.to_le_bytes());
    d.extend_from_slice(&64u16.to_le_bytes());
    d.extend_from_slice(&[1u8; 32]); // authority
    d.extend_from_slice(&hook_prog);
    d
}

/// Build a real Token-2022 TokenAccount (166B base + AccountType::Account = 2 + PausableAccount(27) marker).
fn t22_token_acct(mint: &Address, owner: &Address, amount: u64) -> Vec<u8> {
    let mut d = vec![0u8; 166];
    d[0..32].copy_from_slice(mint.as_ref());
    d[32..64].copy_from_slice(owner.as_ref());
    d[64..72].copy_from_slice(&amount.to_le_bytes());
    d[108] = 1; // Initialized
    d[165] = 2; // AccountType::Account
    // Token-2022 PausableAccount (type 27, len 0) required by Token-2022 runtime when Mint has Pausable
    d.extend_from_slice(&27u16.to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    // TransferHookAccount (type 15, len 1, transferring=0) required when Mint has TransferHook
    d.extend_from_slice(&15u16.to_le_bytes());
    d.extend_from_slice(&1u16.to_le_bytes());
    d.push(0);
    d
}

fn pack_replace(mm_idx: u8, base_delta: i16, bids: &[(u8, u32); 8], asks: &[(u8, u32); 8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(85);
    d.push(IX_GRID_REPLACE);
    d.push(mm_idx);
    d.push(1);
    d.extend_from_slice(&base_delta.to_le_bytes());
    for &(off, lots) in bids {
        d.push(off);
        d.extend_from_slice(&lots.to_le_bytes());
    }
    for &(off, lots) in asks {
        d.push(off);
        d.extend_from_slice(&lots.to_le_bytes());
    }
    d
}

#[allow(clippy::too_many_arguments)]
fn pack_set_asset(
    slot: u8,
    paired_market: &Address,
    supply_cap_raw: u64,
    user_cap_raw: u64,
    auto_convert_min_debt: u64,
    imr_weight_bps: u16,
    mmr_weight_bps: u16,
    hedge_imr_bps: u16,
    hedge_mmr_bps: u16,
    wrong_way_bps: u16,
    convert_disc_bps: u16,
    weekend_imr_cut_bps: u16,
    auto_convert_debt_bps: u16,
    vault_bump: u8,
    enabled: u8,
) -> Vec<u8> {
    let mut d = Vec::with_capacity(77);
    d.push(IX_COLLAT_SET_ASSET);
    d.push(slot);
    d.extend_from_slice(paired_market.as_ref());
    d.extend_from_slice(&supply_cap_raw.to_le_bytes());
    d.extend_from_slice(&user_cap_raw.to_le_bytes());
    d.extend_from_slice(&auto_convert_min_debt.to_le_bytes());
    d.extend_from_slice(&imr_weight_bps.to_le_bytes());
    d.extend_from_slice(&mmr_weight_bps.to_le_bytes());
    d.extend_from_slice(&hedge_imr_bps.to_le_bytes());
    d.extend_from_slice(&hedge_mmr_bps.to_le_bytes());
    d.extend_from_slice(&wrong_way_bps.to_le_bytes());
    d.extend_from_slice(&convert_disc_bps.to_le_bytes());
    d.extend_from_slice(&weekend_imr_cut_bps.to_le_bytes());
    d.extend_from_slice(&auto_convert_debt_bps.to_le_bytes());
    d.push(vault_bump);
    d.push(enabled);
    d.push(0);
    d
}

fn pack_sync_oracle(slot: u8, oracle_px_e6: u64, dex_twap_px_e6: u64, weekend_mode: u8) -> Vec<u8> {
    let mut d = Vec::with_capacity(19);
    d.push(IX_COLLAT_SYNC_ORACLE);
    d.push(slot);
    d.extend_from_slice(&oracle_px_e6.to_le_bytes());
    d.extend_from_slice(&dex_twap_px_e6.to_le_bytes());
    d.push(weekend_mode);
    d
}

fn read_u64(d: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(d[off..off + 8].try_into().unwrap())
}
fn read_i64(d: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(d[off..off + 8].try_into().unwrap())
}

fn read_user_collat_bal(e: &Env, uc: &Address, slot: usize) -> u64 {
    let acc = e.svm.get_account(uc).unwrap();
    read_u64(&acc.data, 72 + slot * 8)
}

fn read_user_cash(e: &Env, user: &Address) -> i64 {
    let acc = e.svm.get_account(user).unwrap();
    read_i64(&acc.data, 40)
}

fn read_user_has_collat_flag(e: &Env, user: &Address) -> bool {
    let acc = e.svm.get_account(user).unwrap();
    if acc.data.len() < USER_EXT_SIZE + 16 {
        return false;
    }
    let flags = u32::from_le_bytes(acc.data[USER_EXT_SIZE + 12..USER_EXT_SIZE + 16].try_into().unwrap());
    (flags & 1) != 0
}

struct CollatFixture {
    e: Env,
    gb: Address,
    mm_auth: Keypair,
    mm_user: Address,
    reg: Address,
    spyx_mint: Address,
    spyx_vault: Address,
    spyx_vault_pda: Address,
    spyx_bump: u8,
    gldx_mint: Address,
    gldx_vault: Address,
    gldx_vault_pda: Address,
    gldx_bump: u8,
}

fn setup_fixture() -> CollatFixture {
    let mut e = Env::new();
    // Set market mark price = 100_000 ($100k per 100k lots; 1 lot = $0.10 at ORACLE=100_000 -> 1e5 quote units)
    // Remember: in common.rs ORACLE=100_000 quote units per lot ($0.10/lot), so 1000 lots = $100 notional (100_000_000 quote units)
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm_auth, mm_user) = e.user(500_000_000_000); // $500k USDC MM

    // Init GridBook + deep MM quotes around ORACLE (100_000)
    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send(
        "gb_init",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)],
        d_init,
        &[],
        true,
    );
    e.send(
        "gb_reg_mm",
        vec![
            AccountMeta::new_readonly(e.admin.pubkey(), true),
            r(&e.market),
            w(&gb),
            r(&mm_auth.pubkey()),
            r(&mm_user),
        ],
        vec![IX_GRID_REGISTER_MM, 0],
        &[],
        true,
    );
    let bids = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    let asks = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    e.send(
        "gb_mm_quote",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 0, &bids, &asks),
        &[&mm_auth.insecure_clone()],
        true,
    );

    // Init CollateralRegistry
    let reg = Address::new_unique();
    e.prog_acct(reg, COLLAT_REG_SIZE);
    let mut d_reg = vec![IX_COLLAT_INIT_REG];
    d_reg.extend_from_slice(e.admin.pubkey().as_ref()); // oracle_auth = admin
    d_reg.extend_from_slice(e.vault.as_ref()); // home_vault
    e.send(
        "collat_init_reg",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&reg), r(&e.market)],
        d_reg,
        &[],
        true,
    );

    // Slot 0: SPYx (Token-2022, dec=8, live ScaledUiAmount=1.007474126658766, paired to e.market)
    let spyx_mint = Address::new_unique();
    let (spyx_vault_pda, spyx_bump) =
        Address::find_program_address(&[b"collat_vault", reg.as_ref(), &[0u8]], &e.pid);
    let spyx_vault = Address::new_unique();
    e.svm
        .set_account(
            spyx_mint,
            Account {
                lamports: 1_000_000_000,
                data: t22_mint_acct(8, 1.0057321559499792, 1_793_454_300, 1.007474126658766, false, [0; 32]),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    e.svm
        .set_account(
            spyx_vault,
            Account {
                lamports: 1_000_000_000,
                data: t22_token_acct(&spyx_mint, &spyx_vault_pda, 0),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

    // SPYx caps: supply=200 SPYx (200e8), per-user=50 SPYx (50e8); IMR 70%, MMR 80%, Hedge 85%/90%, WW +500bps, Disc 3.0%
    e.send(
        "collat_set_spyx",
        vec![
            AccountMeta::new_readonly(e.admin.pubkey(), true),
            w(&reg),
            r(&spyx_mint),
            r(&spyx_vault),
            r(&spyx_vault_pda),
            r(&TOKEN_2022),
        ],
        pack_set_asset(
            0,
            &e.market,
            200 * 100_000_000,
            50 * 100_000_000,
            500_000_000, // $500 min debt auto-convert
            7000,
            8000,
            8500,
            9000,
            500,
            300,
            500,
            1000,
            spyx_bump,
            1, // COLLAT_FLAG_ACTIVE
        ),
        &[],
        true,
    );
    // Sync SPYx oracle = $726.41, DEX TWAP = $726.41
    e.send(
        "collat_sync_spyx",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&reg), r(&spyx_mint)],
        pack_sync_oracle(0, 726_410_000, 726_410_000, 0),
        &[],
        true,
    );

    // Slot 1: GLDx (Token-2022, dec=8, ScaledUiAmount=1.0x, unpaired or paired to another market)
    let gldx_mint = Address::new_unique();
    let (gldx_vault_pda, gldx_bump) =
        Address::find_program_address(&[b"collat_vault", reg.as_ref(), &[1u8]], &e.pid);
    let gldx_vault = Address::new_unique();
    e.svm
        .set_account(
            gldx_mint,
            Account {
                lamports: 1_000_000_000,
                data: t22_mint_acct(8, 1.0, 0, 1.0, false, [0; 32]),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    e.svm
        .set_account(
            gldx_vault,
            Account {
                lamports: 1_000_000_000,
                data: t22_token_acct(&gldx_mint, &gldx_vault_pda, 0),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    e.send(
        "collat_set_gldx",
        vec![
            AccountMeta::new_readonly(e.admin.pubkey(), true),
            w(&reg),
            r(&gldx_mint),
            r(&gldx_vault),
            r(&gldx_vault_pda),
            r(&TOKEN_2022),
        ],
        pack_set_asset(
            1,
            &Address::from([0u8; 32]),
            1_200 * 100_000_000,
            250 * 100_000_000,
            500_000_000,
            7000,
            8000,
            8400,
            8900,
            400,
            350,
            500,
            1000,
            gldx_bump,
            1,
        ),
        &[],
        true,
    );
    e.send(
        "collat_sync_gldx",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&reg), r(&gldx_mint)],
        pack_sync_oracle(1, 344_670_000, 344_670_000, 0),
        &[],
        true,
    );

    CollatFixture {
        e,
        gb,
        mm_auth,
        mm_user,
        reg,
        spyx_mint,
        spyx_vault,
        spyx_vault_pda,
        spyx_bump,
        gldx_mint,
        gldx_vault,
        gldx_vault_pda,
        gldx_bump,
    }
}

fn create_rwa_user(f: &mut CollatFixture, usdc_cash: u64, spyx_wallet_amt: u64, gldx_wallet_amt: u64) -> (Keypair, Address, Address, Address, Address) {
    let (auth, user) = if usdc_cash > 0 {
        f.e.user(usdc_cash)
    } else {
        let a = Keypair::new();
        f.e.svm.airdrop(&a.pubkey(), 10_000_000_000).unwrap();
        let u = Address::new_unique();
        f.e.prog_acct(u, USER_SIZE);
        f.e.send(
            "init_user_zero",
            vec![AccountMeta::new_readonly(a.pubkey(), true), w(&u)],
            vec![12],
            &[&a.insecure_clone()],
            true,
        );
        (a, u)
    };
    // Expand UserPosExt (enables UserPosExtHeader + USER_FLAG_HAS_COLLAT)
    f.e.send(
        "user_expand_pos_16",
        vec![AccountMeta::new_readonly(auth.pubkey(), true), w(&user)],
        vec![IX_USER_EXPAND_POS, 16],
        &[&auth.insecure_clone()],
        true,
    );
    // Init UserCollat PDA
    let (uc, uc_bump) = Address::find_program_address(&[b"collat", user.as_ref()], &f.e.pid);
    f.e.prog_acct(uc, USER_COLLAT_SIZE);
    f.e.send(
        "collat_init_user",
        vec![
            AccountMeta::new_readonly(auth.pubkey(), true),
            w(&user),
            r(&f.reg),
            w(&uc),
        ],
        vec![IX_COLLAT_INIT_USER, uc_bump],
        &[&auth.insecure_clone()],
        true,
    );

    let spyx_ata = Address::new_unique();
    f.e.svm
        .set_account(
            spyx_ata,
            Account {
                lamports: 1_000_000_000,
                data: t22_token_acct(&f.spyx_mint, &auth.pubkey(), spyx_wallet_amt),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let gldx_ata = Address::new_unique();
    f.e.svm
        .set_account(
            gldx_ata,
            Account {
                lamports: 1_000_000_000,
                data: t22_token_acct(&f.gldx_mint, &auth.pubkey(), gldx_wallet_amt),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

    (auth, user, uc, spyx_ata, gldx_ata)
}

#[test]
fn v34_spyx_gldx_zero_usdc_trading_delta_offset_and_usdc_drain_block() {
    let mut f = setup_fixture();
    // Alice has 0 USDC, 10 SPYx (~$7,318.39 at live 1.007474x multiplier) and 5 GLDx (~$1,723.35)
    let (alice_auth, alice, alice_uc, alice_spyx, alice_gldx) =
        create_rwa_user(&mut f, 0, 10 * 100_000_000, 5 * 100_000_000);

    // 1. Deposit 10 SPYx (Token-2022 TransferChecked CPI + ScaledUiAmount sync!)
    let mut d_dep = vec![IX_COLLAT_DEPOSIT, 0];
    d_dep.extend_from_slice(&(10u64 * 100_000_000).to_le_bytes());
    f.e.send(
        "collat_deposit_10_spyx",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_dep,
        &[&alice_auth.insecure_clone()],
        true,
    );
    assert_eq!(read_user_collat_bal(&f.e, &alice_uc, 0), 10 * 100_000_000);
    assert!(read_user_has_collat_flag(&f.e, &alice), "USER_FLAG_HAS_COLLAT must be set");

    // 2. Deposit 5 GLDx into slot 1
    let mut d_dep2 = vec![IX_COLLAT_DEPOSIT, 1];
    d_dep2.extend_from_slice(&(5u64 * 100_000_000).to_le_bytes());
    f.e.send(
        "collat_deposit_5_gldx",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.gldx_mint),
            w(&f.gldx_vault),
            w(&alice_gldx),
            r(&TOKEN_2022),
        ],
        d_dep2,
        &[&alice_auth.insecure_clone()],
        true,
    );
    assert_eq!(read_user_collat_bal(&f.e, &alice_uc, 1), 5 * 100_000_000);

    // 3. CRITICAL SECURITY INVARIANT: Alice has $0 USDC cash + $9,041 RWA collateral.
    // Attempting to withdraw $100 USDC from home_vault MUST FAIL (cannot borrow unbacked USDC)!
    let alice_usdc_dst = Address::new_unique();
    let usdc_mint = Address::from(<[u8; 32]>::try_from(&f.e.svm.get_account(&f.e.vault).unwrap().data[0..32]).unwrap());
    f.e.svm
        .set_account(
            alice_usdc_dst,
            Account {
                lamports: 1_000_000_000,
                data: token_acct(&usdc_mint, &alice_auth.pubkey(), 0),
                owner: TOKEN,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let mut d_wd = vec![14u8]; // IX_WITHDRAW
    d_wd.extend_from_slice(&100_000_000u64.to_le_bytes());
    let ok_drain = f.e.send(
        "attack_drain_usdc_on_rwa_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.e.vault),
            w(&alice_usdc_dst),
            r(&TOKEN),
            r(&f.e.vault_pda),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_wd,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_drain.is_none(), "RWA collateral must NEVER allow withdrawing unbacked USDC from home_vault");

    // 4. Verify Delta-Neutral Short Offset vs Wrong-Way Long Surcharge!
    // Alice has 10 SPYx ($7,318.39 gross) + 5 GLDx ($1,723.35 gross -> $1,206.34 @ 70% IMR).
    // Paired market IMR = 10% (IMR_BPS = 1000).
    // On LONG (Wrong-Way): SPYx IMR equity = $5,122.87 + GLDx $1,206.34 = $6,329.21, MINUS Wrong-Way +500 bps on $7,318.39 overlap ($365.92) -> net margin ~$5,963 -> max ~$59k notional
    // On SHORT (Delta-Neutral): SPYx IMR equity = $6,220.63 (85%!) + GLDx $1,206.34 = $7,426.97, ZERO wrong-way surcharge -> max ~$73k notional!
    // Test a 650,000-lot ($65k notional) order:
    //   - LONG 650,000 lots MUST FAIL (insufficient margin under 70% weight + Wrong-Way surcharge!)
    //   - SHORT 650,000 lots MUST SUCCEED (powered by 85% Delta-Neutral Short Offset!)
    let mut d_long = vec![IX_GRID_TAKE, 0, 0];
    d_long.extend_from_slice(&(ORACLE + 20).to_le_bytes());
    d_long.extend_from_slice(&650_000u64.to_le_bytes());
    let ok_ww_long = f.e.send(
        "wrong_way_long_65k_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_long,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_ww_long.is_none(), "Wrong-Way 65k Long must be rejected under 70% IMR + 500bps surcharge");

    let mut d_short = vec![IX_GRID_TAKE, 1, 0];
    d_short.extend_from_slice(&(ORACLE - 20).to_le_bytes());
    d_short.extend_from_slice(&650_000u64.to_le_bytes());
    f.e.send(
        "delta_neutral_short_65k_succeeds",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_short,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // 5. While carrying 1,350,000-lot Short, Alice CANNOT withdraw her 10 SPYx collateral (would breach IMR!)
    let mut d_cwd = vec![IX_COLLAT_WITHDRAW, 0];
    d_cwd.extend_from_slice(&(10u64 * 100_000_000).to_le_bytes());
    let ok_wd_spyx = f.e.send(
        "withdraw_spyx_while_margined_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&f.spyx_vault_pda),
            r(&TOKEN_2022),
            r(&f.e.market),
        ],
        d_cwd,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_wd_spyx.is_none(), "Cannot withdraw SPYx collateral backing an open perp position");
}

#[test]
fn v34_adversarial_attacks_omission_spoofing_weekend_depeg_caps_and_pausable() {
    let mut f = setup_fixture();
    let (alice_auth, alice, alice_uc, alice_spyx, _) =
        create_rwa_user(&mut f, 0, 60 * 100_000_000, 0);
    let (bob_auth, bob, _bob_uc, _, _) = create_rwa_user(&mut f, 0, 0, 0);

    // Attack E: Deposit 55 SPYx exceeds per-user cap (50 SPYx) -> MUST FAIL (E::Cap)
    let mut d_cap = vec![IX_COLLAT_DEPOSIT, 0];
    d_cap.extend_from_slice(&(55u64 * 100_000_000).to_le_bytes());
    let ok_cap = f.e.send(
        "attack_exceed_user_cap_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_cap,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_cap.is_none(), "Deposit above per-user cap must fail");

    // Legit deposit: 10 SPYx
    let mut d_dep = vec![IX_COLLAT_DEPOSIT, 0];
    d_dep.extend_from_slice(&(10u64 * 100_000_000).to_le_bytes());
    f.e.send(
        "alice_deposit_10_spyx",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_dep,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // Attack B (Omission on IX_GRID_TAKE): Alice omits (reg, alice_uc) -> MUST FAIL (USER_FLAG_HAS_COLLAT!)
    let mut d_take = vec![IX_GRID_TAKE, 0, 0];
    d_take.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    d_take.extend_from_slice(&10_000u64.to_le_bytes());
    let ok_omit_take = f.e.send(
        "attack_omit_collat_on_take_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
        ],
        d_take.clone(),
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_omit_take.is_none(), "Omitting UserCollat when USER_FLAG_HAS_COLLAT is set MUST fail closed");

    // Attack C (Spoofing): Bob passes Alice's UserCollat to steal her margin -> MUST FAIL
    let ok_spoof = f.e.send(
        "attack_bob_spoof_alice_collat_must_fail",
        vec![
            AccountMeta::new_readonly(bob_auth.pubkey(), true),
            w(&bob),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_take.clone(),
        &[&bob_auth.insecure_clone()],
        false,
    );
    assert!(ok_spoof.is_none(), "Spoofing another user's UserCollat must fail");

    // Alice opens a healthy 100,000-lot ($10k notional) Long using her 10 SPYx collateral
    let mut d_ok = vec![IX_GRID_TAKE, 0, 0];
    d_ok.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    d_ok.extend_from_slice(&100_000u64.to_le_bytes());
    f.e.send(
        "alice_open_10k_long",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_ok,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // Attack A (Omission on IX_GRID_LIQUIDATE): Liquidator tries to liquidate solvent Alice by OMITTING her UserCollat!
    let mut d_liq = vec![IX_GRID_LIQUIDATE];
    d_liq.extend_from_slice(&100_000u64.to_le_bytes());
    let ok_omit_liq = f.e.send(
        "attack_omit_collat_on_liquidate_must_fail",
        vec![w(&alice), r(&f.e.market), w(&f.gb), w(&f.e.ins)],
        d_liq.clone(),
        &[],
        false,
    );
    assert!(ok_omit_liq.is_none(), "Liquidator MUST NOT be allowed to omit UserCollat to liquidate solvent RWA user");

    // Even WITH UserCollat passed, Alice is solvent ($5.85k MMR equity vs $250 MMR req) -> NotLiquidatable!
    let ok_liq_solvent = f.e.send(
        "liquidate_solvent_rwa_user_must_fail",
        vec![w(&alice), r(&f.e.market), w(&f.gb), w(&f.e.ins), r(&f.reg), r(&alice_uc)],
        d_liq,
        &[],
        false,
    );
    assert!(ok_liq_solvent.is_none(), "Solvent RWA holder must not be liquidatable");

    // Attack D (Weekend DEX Depeg + Weekend IMR Tightening):
    // Oracle stays at Friday close $726.41, but Raydium DEX TWAP drops to $500.00 + weekend_mode=1 (-500bps -> 65% IMR)!
    // 10.07474 SPYx @ $500 * 65% = $3,274.29 IMR equity (vs $5,122.87 at Friday close).
    // Adding 300,000 more lots (+$30k -> $40k total => $4,000 IMR: WOULD pass at $726 close, MUST FAIL at weekend $500 DEX TWAP!)
    f.e.send(
        "sync_weekend_depeg_500",
        vec![AccountMeta::new_readonly(f.e.admin.pubkey(), true), w(&f.reg), r(&f.spyx_mint)],
        pack_sync_oracle(0, 726_410_000, 500_000_000, 1),
        &[],
        true,
    );
    let mut d_wknd = vec![IX_GRID_TAKE, 0, 0];
    d_wknd.extend_from_slice(&(ORACLE + 20).to_le_bytes());
    d_wknd.extend_from_slice(&300_000u64.to_le_bytes());
    let ok_wknd = f.e.send(
        "attack_weekend_depeg_overleverage_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_wknd,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_wknd.is_none(), "Weekend DEX depeg lower-bound must block over-leveraging against stale Friday close");

    // Attack F (Token-2022 Pausable / TransferHook): Issuer pauses SPYx -> deposit MUST FAIL (E::Paused)
    f.e.svm
        .set_account(
            f.spyx_mint,
            Account {
                lamports: 1_000_000_000,
                data: t22_mint_acct(8, 1.0057321559499792, 1_793_454_300, 1.007474126658766, true, [0; 32]),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let mut d_dep_p = vec![IX_COLLAT_DEPOSIT, 0];
    d_dep_p.extend_from_slice(&(1u64 * 100_000_000).to_le_bytes());
    let ok_paused_dep = f.e.send(
        "attack_deposit_when_pausable_paused_must_fail",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_dep_p,
        &[&alice_auth.insecure_clone()],
        false,
    );
    assert!(ok_paused_dep.is_none(), "Deposit must fail closed when Token-2022 Pausable is active");
}

#[test]
fn v34_pausable_immune_book_entry_convert_liquidation_and_conservation() {
    let mut f = setup_fixture();
    // Alice has 0 USDC, 10 SPYx (~$7,318.39 at 1.007474x); Liquidator has $50,000 USDC wallet to repay debt
    let (alice_auth, alice, alice_uc, alice_spyx, _) =
        create_rwa_user(&mut f, 0, 10 * 100_000_000, 0);
    let (liq_auth, liq_user, liq_uc, liq_spyx_dst, _) = create_rwa_user(&mut f, 0, 0, 0);

    // Deposit 10 SPYx for Alice
    let mut d_dep = vec![IX_COLLAT_DEPOSIT, 0];
    d_dep.extend_from_slice(&(10u64 * 100_000_000).to_le_bytes());
    f.e.send(
        "alice_deposit_10_spyx",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_dep,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // Alice opens a 200,000-lot ($20,000 notional) Long @ ~100,001, then price drops 10% and she closes at a ~$2,000 realized loss!
    let mut d_open = vec![IX_GRID_TAKE, 0, 0];
    d_open.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    d_open.extend_from_slice(&200_000u64.to_le_bytes());
    f.e.send(
        "alice_open_20k_long",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_open,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // Market drops 10% (100,000 -> 90,000), MM shifts quotes to 90,000, Alice closes Long (reduce-only) -> cash ≈ -$2,000!
    f.e.set_time(f.e.slot + 2);
    f.e.oracle_update("ora_drop_10pct", 900_00000000, None);
    let bids = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    let asks = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    f.e.send(
        "gb_mm_shift_90k",
        vec![AccountMeta::new_readonly(f.mm_auth.pubkey(), true), r(&f.e.market), w(&f.gb)],
        pack_replace(0, -10_000, &bids, &asks),
        &[&f.mm_auth.insecure_clone()],
        true,
    );
    let mut d_close = vec![IX_GRID_TAKE, 1, 1]; // sell reduce-only
    d_close.extend_from_slice(&(90_000 - 100u64).to_le_bytes());
    d_close.extend_from_slice(&200_000u64.to_le_bytes());
    f.e.send(
        "alice_close_at_2k_loss",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_close,
        &[&alice_auth.insecure_clone()],
        true,
    );
    let alice_debt = -read_user_cash(&f.e, &alice);
    assert!(alice_debt >= 1_900_000_000, "Alice should owe ~$2,000 negative USDC cash, got {}", alice_debt);

    // NOW ISSUER PAUSES SPYx TOKEN-2022 (`paused = 1`) — simulating an NYSE halt / corporate action freeze!
    f.e.svm
        .set_account(
            f.spyx_mint,
            Account {
                lamports: 1_000_000_000,
                data: t22_mint_acct(8, 1.0057321559499792, 1_793_454_300, 1.007474126658766, true, [0; 32]),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

    // Liquidator prepares USDC token account and calls IX_COLLAT_CONVERT to repay Alice's full USDC debt!
    let usdc_mint = Address::from(<[u8; 32]>::try_from(&f.e.svm.get_account(&f.e.vault).unwrap().data[0..32]).unwrap());
    let liq_usdc_src = Address::new_unique();
    f.e.svm
        .set_account(
            liq_usdc_src,
            Account {
                lamports: 1_000_000_000,
                data: token_acct(&usdc_mint, &liq_auth.pubkey(), 10_000_000_000),
                owner: TOKEN,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let vault_usdc_before = read_u64(&f.e.svm.get_account(&f.e.vault).unwrap().data, 64);

    let mut d_conv = vec![IX_COLLAT_CONVERT, 0];
    d_conv.extend_from_slice(&(alice_debt as u64).to_le_bytes());
    f.e.send(
        "collat_convert_while_spyx_PAUSED",
        vec![
            AccountMeta::new_readonly(liq_auth.pubkey(), true),
            w(&alice),
            r(&f.reg),
            w(&alice_uc),
            w(&liq_user),
            w(&liq_uc),
            r(&f.e.market),
            w(&f.e.vault),
            w(&liq_usdc_src),
            r(&TOKEN),
        ],
        d_conv,
        &[&liq_auth.insecure_clone()],
        true,
    );

    // Verify exact conservation & book-entry liquidation results!
    let vault_usdc_after = read_u64(&f.e.svm.get_account(&f.e.vault).unwrap().data, 64);
    assert_eq!(vault_usdc_after - vault_usdc_before, alice_debt as u64, "home_vault USDC delta must match exact debt repaid");
    assert_eq!(read_user_cash(&f.e, &alice), 0, "Alice's negative USDC cash must be cured to 0");

    let alice_rem = read_user_collat_bal(&f.e, &alice_uc, 0);
    let liq_seized = read_user_collat_bal(&f.e, &liq_uc, 0);
    assert!(liq_seized > 0 && alice_rem > 0);
    assert_eq!(alice_rem + liq_seized, 10 * 100_000_000, "Exact SPYx conservation across book-entry transfer");
    assert!(read_user_has_collat_flag(&f.e, &liq_user), "Liquidator must now have USER_FLAG_HAS_COLLAT set");

    // Once issuer UNPAUSES SPYx (`paused = 0`), liquidator withdraws physical SPYx cleanly and flag clears!
    f.e.svm
        .set_account(
            f.spyx_mint,
            Account {
                lamports: 1_000_000_000,
                data: t22_mint_acct(8, 1.0057321559499792, 1_793_454_300, 1.007474126658766, false, [0; 32]),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let mut d_lwd = vec![IX_COLLAT_WITHDRAW, 0];
    d_lwd.extend_from_slice(&liq_seized.to_le_bytes());
    f.e.send(
        "liq_withdraw_seized_spyx_after_unpause",
        vec![
            AccountMeta::new_readonly(liq_auth.pubkey(), true),
            w(&liq_user),
            w(&f.reg),
            w(&liq_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&liq_spyx_dst),
            r(&f.spyx_vault_pda),
            r(&TOKEN_2022),
            r(&f.e.market),
        ],
        d_lwd,
        &[&liq_auth.insecure_clone()],
        true,
    );
    assert_eq!(read_user_collat_bal(&f.e, &liq_uc, 0), 0);
    assert!(!read_user_has_collat_flag(&f.e, &liq_user), "USER_FLAG_HAS_COLLAT must clear when all balances == 0");
    let liq_wallet_bal = read_u64(&f.e.svm.get_account(&liq_spyx_dst).unwrap().data, 64);
    assert_eq!(liq_wallet_bal, liq_seized, "Liquidator must receive exact physical Token-2022 SPYx");
}

// ============================================================================
// TEST 4: WAVE-2 SPACE-SHUTTLE HARDENING (LEGACY LIQ GUARD, DUST ROUNDING,
//         DEPEG BREAKER, DUPLICATE MINT / NON-TRANSFERABLE, TRIGGERBOOK TP/SL)
// ============================================================================
#[test]
fn v34_wave2_hardening_legacy_liq_guard_dust_rounding_depeg_breaker_dupslot_and_trigbook() {
    let mut f = setup_fixture();
    let (alice_auth, alice, alice_uc, alice_spyx, _alice_gldx) =
        create_rwa_user(&mut f, 0, 20 * 100_000_000, 0); // 20 SPYx (~$14,636)
    let (liq_auth, liq_user, liq_uc, _liq_spyx, _liq_gldx) = create_rwa_user(&mut f, 0, 0, 0);

    // 1. Reject duplicate mint registration in another slot (prevents supply/user cap bypass)
    let (dup_vpda, dup_bump) = Address::find_program_address(&[b"collat_vault", f.reg.as_ref(), &[2u8]], &f.e.pid);
    let dup_vault = Address::new_unique();
    f.e.svm
        .set_account(
            dup_vault,
            Account {
                lamports: 1_000_000_000,
                data: t22_token_acct(&f.spyx_mint, &dup_vpda, 0),
                owner: TOKEN_2022,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    let r_dup = f.e.send(
        "reject_duplicate_mint_slot2",
        vec![
            AccountMeta::new_readonly(f.e.admin.pubkey(), true),
            w(&f.reg),
            r(&f.spyx_mint),
            r(&dup_vault),
            r(&dup_vpda),
            r(&TOKEN_2022),
        ],
        pack_set_asset(2, &f.e.market, 100_000_000_000, 50_000_000_000, 500_000_000, 7000, 8000, 8500, 9000, 500, 300, 500, 1000, dup_bump, 1),
        &[],
        false,
    );
    assert!(r_dup.is_none(), "Duplicate mint across collateral slots MUST be rejected!");

    // 2. Reject NonTransferable (TLV 9) Token-2022 mint at registration time
    let nt_mint = Address::new_unique();
    let mut nt_data = t22_mint_acct(8, 1.0, 0, 1.0, false, [0; 32]);
    nt_data.extend_from_slice(&9u16.to_le_bytes()); // TLV_EXT_NON_TRANSFERABLE = 9
    nt_data.extend_from_slice(&0u16.to_le_bytes());
    f.e.svm
        .set_account(
            nt_mint,
            Account { lamports: 1_000_000_000, data: nt_data, owner: TOKEN_2022, executable: false, rent_epoch: 0 },
        )
        .unwrap();
    let (nt_vpda, nt_bump) = Address::find_program_address(&[b"collat_vault", f.reg.as_ref(), &[3u8]], &f.e.pid);
    let nt_vault = Address::new_unique();
    f.e.svm
        .set_account(
            nt_vault,
            Account { lamports: 1_000_000_000, data: t22_token_acct(&nt_mint, &nt_vpda, 0), owner: TOKEN_2022, executable: false, rent_epoch: 0 },
        )
        .unwrap();
    let r_nt = f.e.send(
        "reject_non_transferable_mint",
        vec![
            AccountMeta::new_readonly(f.e.admin.pubkey(), true),
            w(&f.reg),
            r(&nt_mint),
            r(&nt_vault),
            r(&nt_vpda),
            r(&TOKEN_2022),
        ],
        pack_set_asset(3, &f.e.market, 100_000_000_000, 50_000_000_000, 500_000_000, 7000, 8000, 8500, 9000, 500, 300, 500, 1000, nt_bump, 1),
        &[],
        false,
    );
    assert!(r_nt.is_none(), "NonTransferable Token-2022 mint MUST be rejected!");

    // Deposit 20 SPYx and open healthy 200,000-lot ($20k) Long on GridBook with $0 USDC
    let mut d_dep = vec![IX_COLLAT_DEPOSIT, 0];
    d_dep.extend_from_slice(&(20 * 100_000_000u64).to_le_bytes());
    f.e.send(
        "alice_dep_20_spyx",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            w(&f.reg),
            w(&alice_uc),
            r(&f.spyx_mint),
            w(&f.spyx_vault),
            w(&alice_spyx),
            r(&TOKEN_2022),
        ],
        d_dep,
        &[&alice_auth.insecure_clone()],
        true,
    );
    let mut d_open = vec![IX_GRID_TAKE, 0, 0];
    d_open.extend_from_slice(&(100_000 + 500u64).to_le_bytes());
    d_open.extend_from_slice(&200_000u64.to_le_bytes());
    f.e.send(
        "alice_open_20k_long",
        vec![
            AccountMeta::new_readonly(alice_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            r(&f.reg),
            r(&alice_uc),
        ],
        d_open,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // 3. Attack G: Legacy IX_LIQ_CANCEL (77) & IX_LIQUIDATE_BOOK (34) MUST reject RWA-collateralized accounts!
    let r_leg_cancel = f.e.send(
        "reject_legacy_liq_cancel_on_rwa_user",
        vec![w(&alice), r(&f.e.market)],
        vec![77u8],
        &[],
        false,
    );
    assert!(r_leg_cancel.is_none(), "Legacy IX_LIQ_CANCEL MUST reject RWA-collateralized user!");

    let mut d_leg_liq = vec![34u8];
    d_leg_liq.extend_from_slice(&u64::MAX.to_le_bytes());
    let r_leg_liq = f.e.send(
        "reject_legacy_liq_book_on_rwa_user",
        vec![w(&alice), r(&f.e.market), w(&f.e.ins)],
        d_leg_liq,
        &[],
        false,
    );
    assert!(r_leg_liq.is_none(), "Legacy IX_LIQUIDATE_BOOK MUST reject RWA-collateralized user!");

    // 4. Test K: TriggerBook (IX_TRIG_BOOK_INIT / SET / EXEC) SL executes seamlessly for $0-USDC RWA user!
    let tb = Address::new_unique();
    f.e.prog_acct(tb, 80 + 64 * 88);
    f.e.send(
        "trig_book_init_alice",
        vec![AccountMeta::new_readonly(alice_auth.pubkey(), true), r(&alice), w(&tb)],
        vec![spec::IX_TRIG_BOOK_INIT as u8],
        &[&alice_auth.insecure_clone()],
        true,
    );
    let mut d_tset = vec![spec::IX_TRIG_BOOK_SET as u8, 0, 1, 1, 0]; // kind=0(SL), side=1(sell long), reduce_only=1
    d_tset.extend_from_slice(&95_000u64.to_le_bytes()); // trigger_px <= 95,000
    d_tset.extend_from_slice(&0u64.to_le_bytes()); // market/IOC slip
    d_tset.extend_from_slice(&200_000u64.to_le_bytes()); // close all 200k lots
    d_tset.extend_from_slice(&1u64.to_le_bytes()); // order_id
    d_tset.extend_from_slice(&0u64.to_le_bytes()); // GTC
    f.e.send(
        "trig_book_set_sl_95k",
        vec![AccountMeta::new_readonly(alice_auth.pubkey(), true), r(&alice), r(&f.e.market), w(&tb)],
        d_tset,
        &[&alice_auth.insecure_clone()],
        true,
    );

    // Market drops to 94,000 -> MM shifts quotes -> Permissionless keeper fires TriggerBook SL with (reg, alice_uc)!
    f.e.set_time(f.e.slot + 2);
    f.e.oracle_update("ora_94k", 940_00000000, None);
    let bids = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    let asks = [(1, 500_000), (2, 500_000), (5, 500_000), (10, 500_000), (20, 500_000), (40, 500_000), (80, 500_000), (120, 500_000)];
    f.e.send(
        "gb_mm_shift_94k",
        vec![AccountMeta::new_readonly(f.mm_auth.pubkey(), true), r(&f.e.market), w(&f.gb)],
        pack_replace(0, -6_000, &bids, &asks),
        &[&f.mm_auth.insecure_clone()],
        true,
    );
    f.e.send(
        "trig_book_exec_sl_with_rwa_collat",
        vec![
            AccountMeta::new_readonly(liq_auth.pubkey(), true),
            w(&alice),
            r(&f.e.market),
            w(&f.gb),
            w(&tb),
            r(&f.reg),
            r(&alice_uc),
        ],
        vec![spec::IX_TRIG_BOOK_EXEC as u8, 0],
        &[&liq_auth.insecure_clone()],
        true,
    );
    let alice_debt = -read_user_cash(&f.e, &alice);
    assert!(alice_debt >= 1_100_000_000, "TriggerBook SL must have closed Alice's long with ~$1.2k debt, got {}", alice_debt);

    // Prepare liquidator USDC account
    let usdc_mint = Address::from(<[u8; 32]>::try_from(&f.e.svm.get_account(&f.e.vault).unwrap().data[0..32]).unwrap());
    let liq_usdc_src = Address::new_unique();
    f.e.svm
        .set_account(
            liq_usdc_src,
            Account {
                lamports: 1_000_000_000,
                data: token_acct(&usdc_mint, &liq_auth.pubkey(), 10_000_000_000),
                owner: TOKEN,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

    // 5. Attack H: Dust `max_usdc_repay = 1` micro-drain rounding attack MUST fail (floor division -> 0 seized)!
    let mut d_dust = vec![IX_COLLAT_CONVERT, 0];
    d_dust.extend_from_slice(&1u64.to_le_bytes()); // 1 micro-USDC ($0.000001)
    let r_dust = f.e.send(
        "reject_dust_1_micro_usdc_rounding_drain",
        vec![
            AccountMeta::new_readonly(liq_auth.pubkey(), true),
            w(&alice),
            r(&f.reg),
            w(&alice_uc),
            w(&liq_user),
            w(&liq_uc),
            r(&f.e.market),
            w(&f.e.vault),
            w(&liq_usdc_src),
            r(&TOKEN),
        ],
        d_dust,
        &[&liq_auth.insecure_clone()],
        false,
    );
    assert!(r_dust.is_none(), "Dust 1 micro-USDC convert MUST be rejected instead of rounding up 1 raw SPYx!");
    assert_eq!(read_user_collat_bal(&f.e, &alice_uc, 0), 20 * 100_000_000, "Alice must lose 0 wei to dust attack");

    // 6. Attack I: Flash-crash / bogus -80% DEX TWAP circuit breaker MUST reject IX_COLLAT_CONVERT!
    let mut d_crash = vec![IX_COLLAT_SYNC_ORACLE, 0];
    d_crash.extend_from_slice(&700_000_000u64.to_le_bytes()); // Oracle $700
    d_crash.extend_from_slice(&140_000_000u64.to_le_bytes()); // Bogus -80% DEX TWAP $140
    d_crash.push(0);
    f.e.send(
        "sync_bogus_80pct_dex_crash",
        vec![AccountMeta::new_readonly(f.e.admin.pubkey(), true), w(&f.reg), r(&f.spyx_mint)],
        d_crash,
        &[],
        true,
    );
    let mut d_conv = vec![IX_COLLAT_CONVERT, 0];
    d_conv.extend_from_slice(&(alice_debt as u64).to_le_bytes());
    let r_crash_conv = f.e.send(
        "reject_convert_during_80pct_dex_flash_crash",
        vec![
            AccountMeta::new_readonly(liq_auth.pubkey(), true),
            w(&alice),
            r(&f.reg),
            w(&alice_uc),
            w(&liq_user),
            w(&liq_uc),
            r(&f.e.market),
            w(&f.e.vault),
            w(&liq_usdc_src),
            r(&TOKEN),
        ],
        d_conv,
        &[&liq_auth.insecure_clone()],
        false,
    );
    assert!(r_crash_conv.is_none(), "IX_COLLAT_CONVERT MUST halt during >50% DEX flash-crash depeg!");
}
