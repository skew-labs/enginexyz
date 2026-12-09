//! Multi-Asset RWA & Tokenized Equity Collateral Engine (`collat` v3.4)
//!
//! Designed specifically for 24/7 TradFi Perps on Solana with V1 launch focus on
//! `SPYx` (Backed S&P 500 ETF, Token-2022 `ScaledUiAmount`) and `GLDx` (Backed Gold ETF,
//! Token-2022 `ScaledUiAmount`), while supporting up to `4` collateral assets across both
//! Token-2022 and Classic SPL (`XAUT0`, `NVDAx`, `USDY`, etc.) with zero program redeployment.
//!
//! NOTE (Kubernetes "Space Shuttle" Rule):
//! Every invariant here protects custody conservation and solvency against real Solana RWA
//! failure modes observed on Mainnet. Do NOT simplify, reorder, or relax any check without
//! proving every attack scenario in `program-tests/tests/rwa_collat.rs`:
//! 1. **Single-USDC Settlement Preserved**: `GridBook`, `PegBook`, funding, and realized PnL
//!    stay 100% denominated in `u.cash` (USDC). RWA tokens sit in isolated collateral vaults
//!    and contribute haircut-weighted equity to `phealth_ext` / `health_np_ext` / `worst_ok_ext`.
//! 2. **Anti-Omission & Anti-Spoofing**: Whenever `UserCollat` holds any non-zero RWA balance,
//!    `USER_FLAG_HAS_COLLAT` is set in `UserPosExtHeader.flags`. Every health check fails closed
//!    if the flag is set and a verified `(CollateralRegistry, UserCollat)` pair is omitted.
//! 3. **Zero-Float Token-2022 `ScaledUiAmount` (TLV 25) + Extension Audit**: Parses Token-2022
//!    Mint TLV bytes natively in `#![no_std]` integer bit-math (`f64` -> `scale_e9: u64`),
//!    rejects deposits when `Pausable(26)` is paused or `TransferHook(14)` has an active hook.
//! 4. **Actual Vault Balance Delta Accounting**: `IX_COLLAT_DEPOSIT` credits `bal_after - bal_before`
//!    rather than trusting caller `amount`, neutralizing TransferFee/hook discrepancies.
//! 5. **Delta-Neutral Short Offset & Wrong-Way Risk Surcharge**: Matches collateral notional
//!    against the paired perp market in `1e-6 USDC` units (works identically for `SPYx <-> SP500`
//!    and `GLDx <-> GOLD`). Short perp hedges unlock higher collateral weight; same-asset perp
//!    longs incur an explicit Wrong-Way IMR surcharge.
//! 6. **Dual-Oracle Lower-Bound Valuation**: Uses `min(oracle_px_e6, dex_twap_px_e6)` so weekend
//!    DEX depegs cannot be exploited to borrow/leverage against stale Friday closing prices.
//! 7. **`Pausable`-Immune Book-Entry Liquidation (`IX_COLLAT_CONVERT`)**: Liquidators pay real
//!    USDC into `home_vault` to cure `victim.cash < 0` or MMR breach and receive RWA collateral
//!    via internal `UserCollat` ledger transfer — ZERO Token-2022 CPI runs during liquidation,
//!    so issuer halts/pauses can NEVER brick protocol solvency.

use super::*;
use pinocchio::instruction::{InstructionAccount, InstructionView};
use pinocchio::sysvars::Sysvar;

pub const DISC_COLLAT_REG: u64 = 0x50455250434F4C52; // "PERPCOLR"
pub const DISC_USER_COLLAT: u64 = 0x5045525055434F4C; // "PERPUCOL"
pub const MAX_COLLAT_ASSETS: usize = 4;
pub const SCALE_E9: u64 = 1_000_000_000;
pub const SCALE_E9_MIN: u64 = 1_000_000; // 0.001x lower sanity bound
pub const SCALE_E9_MAX: u64 = 1_000_000_000_000; // 1,000x upper sanity bound

/// `UserPosExtHeader.flags` bit 0: user has non-zero RWA collateral and MUST pass
/// verified `(CollateralRegistry, UserCollat)` into every cross-margin health check.
pub const USER_FLAG_HAS_COLLAT: u32 = 1 << 0;

/// `CollatAsset.enabled` flags
pub const COLLAT_FLAG_ACTIVE: u8 = 1 << 0;
pub const COLLAT_FLAG_DEPOSIT_PAUSED: u8 = 1 << 1;
pub const COLLAT_FLAG_WEEKEND_MODE: u8 = 1 << 2;

/// SPL Token-2022 Program ID (`TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb`)
pub const TOKEN_2022_ID_BYTES: [u8; 32] = [
    6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252, 77,
    131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
];

/// Token-2022 Mint Account TLV extension type tags (from spl-token-2022)
const TLV_EXT_DEFAULT_ACCOUNT_STATE: u16 = 6;
const TLV_EXT_NON_TRANSFERABLE: u16 = 9;
const TLV_EXT_TRANSFER_HOOK: u16 = 14;
const TLV_EXT_SCALED_UI_AMOUNT: u16 = 25;
const TLV_EXT_PAUSABLE: u16 = 26;
const MINT_BASE_LEN: usize = 82;
const MINT_TLV_START: usize = 166; // 82B mint + 83B padding + 1B AccountType::Mint (1)
/// Max sanity price in 1e-6 USDC ($100,000 per UI token; prevents u128 overflow & fat-finger typos)
pub const MAX_COLLAT_PX_E6: u64 = 100_000_000_000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CollatAsset {
    pub mint: Key,                  // 32 B
    pub token_program: Key,         // 32 B (SPL Token or Token-2022)
    pub vault: Key,                 // 32 B (protocol-owned token account)
    pub paired_market: Key,         // 32 B (paired Perp Market for Delta-Offset & Wrong-Way)
    pub supply_cap_raw: u64,        // 8 B  (global max raw token units)
    pub user_cap_raw: u64,          // 8 B  (per-user max raw token units)
    pub total_raw: u64,             // 8 B  (sum of all UserCollat.raw_bal[slot]; <= vault balance)
    pub scale_e9: u64,              // 8 B  (ScaledUiAmount * 1e9; 1e9 for 1.0x / Classic SPL)
    pub oracle_px_e6: u64,          // 8 B  (TradFi oracle price in 1e-6 USDC per 1.0 UI token)
    pub dex_twap_px_e6: u64,        // 8 B  (Solana DEX 15m TWAP in 1e-6 USDC per 1.0 UI token)
    pub last_px_slot: u64,          // 8 B  (freshness slot)
    pub auto_convert_min_debt: u64, // 8 B  (min -u.cash in 1e-6 USDC to trigger convert)
    pub imr_weight_bps: u16,        // 2 B  (e.g. 7000 = 70%)
    pub mmr_weight_bps: u16,        // 2 B  (e.g. 8000 = 80%)
    pub hedge_imr_bps: u16,         // 2 B  (e.g. 8500 = 85%)
    pub hedge_mmr_bps: u16,         // 2 B  (e.g. 9000 = 90%)
    pub wrong_way_bps: u16,         // 2 B  (e.g. 500 = +5% IMR surcharge on same-asset perp long)
    pub convert_disc_bps: u16,      // 2 B  (e.g. 300 = 3.0% liquidator conversion discount)
    pub weekend_imr_cut_bps: u16,   // 2 B  (e.g. 500 = -5% IMR weight during weekend/earnings)
    pub auto_convert_debt_bps: u16, // 2 B  (e.g. 1000 = 10% of collateral value)
    pub decimals: u8,               // 1 B  (8 for SPYx/GLDx, 6 for XAUT0)
    pub vault_bump: u8,             // 1 B  (PDA signer bump for ["collat_vault", reg, slot])
    pub enabled: u8,                // 1 B  (COLLAT_FLAG_*)
    pub is_token_2022: u8,          // 1 B  (1 = Token-2022, 0 = Classic SPL)
    pub _pad: [u8; 4],              // 4 B
} // 216 B

#[repr(C)]
pub struct CollateralRegistry {
    pub disc: u64,                                // 8 B
    pub authority: Key,                           // 32 B (must match m.admin)
    pub oracle_auth: Key,                         // 32 B (authorized oracle/TWAP updater)
    pub home_vault: Key,                          // 32 B (USDC home_vault)
    pub n_assets: u64,                            // 8 B
    pub assets: [CollatAsset; MAX_COLLAT_ASSETS], // 864 B
} // 976 B

#[repr(C)]
pub struct UserCollat {
    pub disc: u64,                         // 8 B
    pub user: Key,                         // 32 B (User account key)
    pub registry: Key,                     // 32 B (CollateralRegistry key)
    pub raw_bal: [u64; MAX_COLLAT_ASSETS], // 32 B
    pub bump: u8,                          // 1 B
    pub _pad: [u8; 7],                     // 7 B
} // 112 B

pub const COLLAT_ASSET_SIZE: usize = core::mem::size_of::<CollatAsset>();
pub const COLLAT_REG_SIZE: usize = core::mem::size_of::<CollateralRegistry>();
pub const USER_COLLAT_SIZE: usize = core::mem::size_of::<UserCollat>();

const _: () = {
    assert!(COLLAT_ASSET_SIZE == 216);
    assert!(COLLAT_REG_SIZE == 112 + MAX_COLLAT_ASSETS * 216);
    assert!(COLLAT_REG_SIZE == 976);
    assert!(USER_COLLAT_SIZE == 112);
    assert!(COLLAT_REG_SIZE % 8 == 0 && USER_COLLAT_SIZE % 8 == 0);
};

// ============================================================================
// PURE INTEGER IEEE-754 f64 -> FIXED-POINT scale_e9 DECODER (#![no_std])
// ============================================================================

/// Convert raw IEEE-754 `f64` bits (from Token-2022 `ScaledUiAmountConfig`) into fixed-point
/// `scale_e9 = floor(val * 1e9)` using pure integer bit-math (zero soft-float builtins, zero NaN UB).
/// Returns `None` if negative, zero, NaN, Inf, or outside `[SCALE_E9_MIN, SCALE_E9_MAX]`.
#[inline]
pub(crate) fn f64_bits_to_scale_e9(bits: u64) -> Option<u64> {
    let sign = bits >> 63;
    let exp_raw = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & 0x000F_FFFF_FFFF_FFFF;
    if sign != 0 || exp_raw == 0 || exp_raw == 0x7FF {
        return None; // reject negative, zero, subnormal, Inf, NaN
    }
    // value = (2^52 + frac) * 2^(exp_raw - 1023 - 52)
    let mant: u128 = (1u128 << 52) | (frac as u128);
    let shift: i32 = exp_raw - 1023 - 52;
    let scaled_num: u128 = mant.checked_mul(SCALE_E9 as u128)?;
    let out: u128 = if shift >= 0 {
        if shift > 60 {
            return None;
        }
        scaled_num.checked_shl(shift as u32)?
    } else {
        let rshift = (-shift) as u32;
        if rshift >= 128 {
            0
        } else {
            scaled_num >> rshift
        }
    };
    if out < SCALE_E9_MIN as u128 || out > SCALE_E9_MAX as u128 {
        return None;
    }
    Some(out as u64)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MintTlvStatus {
    pub decimals: u8,
    pub scale_e9: u64,
    pub paused: bool,
    pub hook_active: bool,
    pub non_transferable: bool,
    pub default_frozen: bool,
}

/// Inspect an SPL Token or Token-2022 Mint account directly from raw bytes.
/// Verifies owner matches `expected_token_prog`, extracts `decimals`, and for Token-2022
/// walks the TLV extension header (`offset 166`) for `ScaledUiAmount(25)`, `Pausable(26)`,
/// `TransferHook(14)`, `NonTransferable(9)`, and `DefaultAccountState(6)`.
#[inline(never)]
pub(crate) fn inspect_mint_account(
    mint_acc: &AccountView,
    expected_mint: &Key,
    expected_token_prog: &Key,
    is_token_2022: bool,
    now_ts: i64,
) -> Result<MintTlvStatus, ProgramError> {
    if key(mint_acc) != *expected_mint {
        return Err(err(E::BadAccount));
    }
    if mint_acc.owner().as_ref() != expected_token_prog {
        return Err(err(E::TokenProgram));
    }
    let data = unsafe { mint_acc.borrow_unchecked() };
    if data.len() < MINT_BASE_LEN {
        return Err(err(E::BadAccount));
    }
    // SPL Mint layout: is_initialized @ offset 45, decimals @ offset 44
    if data[45] == 0 {
        return Err(err(E::BadAccount));
    }
    let decimals = data[44];
    if decimals > 12 {
        return Err(err(E::BadData));
    }

    let mut scale_e9 = SCALE_E9;
    let mut paused = false;
    let mut hook_active = false;
    let mut non_transferable = false;
    let mut default_frozen = false;

    if is_token_2022 && data.len() > MINT_TLV_START && data[165] == 1 {
        let mut pos = MINT_TLV_START;
        let mut guard = 0usize;
        while pos + 4 <= data.len() && guard < 32 {
            guard += 1;
            let etype = u16::from_le_bytes([data[pos], data[pos + 1]]);
            let elen = u16::from_le_bytes([data[pos + 2], data[pos + 3]]) as usize;
            pos += 4;
            if etype == 0 && elen == 0 {
                break;
            }
            if pos.checked_add(elen).map_or(true, |end| end > data.len()) {
                return Err(err(E::BadData));
            }
            let edata = &data[pos..pos + elen];
            pos += elen;

            if etype == TLV_EXT_SCALED_UI_AMOUNT && elen >= 56 {
                let mult_bits = u64::from_le_bytes(edata[32..40].try_into().unwrap());
                let eff_ts = i64::from_le_bytes(edata[40..48].try_into().unwrap());
                let new_mult_bits = u64::from_le_bytes(edata[48..56].try_into().unwrap());
                let active_bits = if eff_ts > 0 && now_ts >= eff_ts {
                    new_mult_bits
                } else {
                    mult_bits
                };
                scale_e9 = f64_bits_to_scale_e9(active_bits).ok_or(err(E::Oracle))?;
            } else if etype == TLV_EXT_PAUSABLE && elen >= 33 {
                if edata[32] != 0 {
                    paused = true;
                }
            } else if etype == TLV_EXT_TRANSFER_HOOK && elen >= 64 {
                if edata[32..64].iter().any(|&b| b != 0) {
                    hook_active = true;
                }
            } else if etype == TLV_EXT_NON_TRANSFERABLE {
                non_transferable = true;
            } else if etype == TLV_EXT_DEFAULT_ACCOUNT_STATE && elen >= 1 {
                if edata[0] == 2 {
                    default_frozen = true;
                }
            }
        }
    }

    Ok(MintTlvStatus {
        decimals,
        scale_e9,
        paused,
        hook_active,
        non_transferable,
        default_frozen,
    })
}

/// Read SPL Token / Token-2022 TokenAccount amount (u64 LE @ offset 64) and verify mint & owner.
#[inline]
fn token_account_amount(
    acc: &AccountView,
    expected_prog: &Key,
    expected_mint: &Key,
    expected_owner: Option<&Key>,
) -> Result<u64, ProgramError> {
    if acc.owner().as_ref() != expected_prog {
        return Err(err(E::TokenProgram));
    }
    let data = unsafe { acc.borrow_unchecked() };
    if data.len() < 165 {
        return Err(err(E::BadAccount));
    }
    if &data[0..32] != expected_mint {
        return Err(err(E::BadAccount));
    }
    if let Some(ow) = expected_owner {
        if &data[32..64] != ow {
            return Err(err(E::BadAccount));
        }
    }
    // state @ 108: 1 = Initialized, 2 = Frozen
    if data[108] != 1 {
        return Err(err(E::Paused));
    }
    Ok(u64::from_le_bytes(data[64..72].try_into().unwrap()))
}

/// Token-program agnostic `TransferChecked` (instruction tag `12`, works identically on
/// Classic SPL Token AND Token-2022).
#[inline]
fn cpi_transfer_checked(
    token_prog: &AccountView,
    src: &AccountView,
    mint: &AccountView,
    dst: &AccountView,
    authority: &AccountView,
    amount: u64,
    decimals: u8,
    signers: &[Signer],
) -> ProgramResult {
    let mut data = [0u8; 10];
    data[0] = 12; // TransferChecked
    data[1..9].copy_from_slice(&amount.to_le_bytes());
    data[9] = decimals;
    let accounts = [
        InstructionAccount::writable(src.address()),
        InstructionAccount::readonly(mint.address()),
        InstructionAccount::writable(dst.address()),
        InstructionAccount::readonly_signer(authority.address()),
    ];
    let ix = InstructionView {
        program_id: token_prog.address(),
        accounts: &accounts,
        data: &data,
    };
    pinocchio::cpi::invoke_signed(&ix, &[src, mint, dst, authority], signers)
}

#[inline(always)]
fn pow10_u128(dec: u8) -> u128 {
    match dec {
        0 => 1,
        1 => 10,
        2 => 100,
        3 => 1_000,
        4 => 10_000,
        5 => 100_000,
        6 => 1_000_000,
        7 => 10_000_000,
        8 => 100_000_000,
        9 => 1_000_000_000,
        10 => 10_000_000_000,
        11 => 100_000_000_000,
        _ => 1_000_000_000_000,
    }
}

/// Conservative dual-oracle collateral valuation price in `1e-6 USDC` per `1.0` UI token:
/// `min(oracle_px_e6, dex_twap_px_e6)` when DEX TWAP is populated (defeats weekend depeg exploits).
#[inline(always)]
pub(crate) fn effective_collat_px_e6(asset: &CollatAsset) -> u64 {
    if asset.dex_twap_px_e6 > 0 && asset.dex_twap_px_e6 < asset.oracle_px_e6 {
        asset.dex_twap_px_e6
    } else {
        asset.oracle_px_e6
    }
}

/// Gross collateral value in `1e-6 USDC` quote units (`u.cash` units), rounded DOWN conservatively.
#[inline(always)]
pub(crate) fn collat_gross_usd(raw_bal: u64, asset: &CollatAsset, px_e6: u64) -> Option<u128> {
    if raw_bal == 0 || px_e6 == 0 || asset.scale_e9 == 0 {
        return Some(0);
    }
    let ui_scaled = (raw_bal as u128)
        .checked_mul(asset.scale_e9 as u128)?
        / (SCALE_E9 as u128);
    let dec_div = pow10_u128(asset.decimals);
    Some(ui_scaled.checked_mul(px_e6 as u128)? / dec_div)
}

/// Check if `user_acc` has `USER_FLAG_HAS_COLLAT` set in its `UserPosExtHeader`.
#[inline(always)]
pub(crate) fn user_has_collat_flag(user_acc: &AccountView) -> bool {
    let len = user_acc.data_len();
    if len < USER_EXT_SIZE + oracle_hub::USER_POS_EXT_HDR_SIZE {
        return false;
    }
    let data = unsafe { user_acc.borrow_unchecked() };
    let hp = unsafe { data.as_ptr().add(USER_EXT_SIZE) };
    let hdr = unsafe { &*(hp as *const oracle_hub::UserPosExtHeader) };
    hdr.magic == oracle_hub::USER_POS_EXT_MAGIC && (hdr.flags & USER_FLAG_HAS_COLLAT) != 0
}

#[inline(always)]
pub(crate) fn set_user_collat_flag(user_acc: &AccountView, on: bool) -> ProgramResult {
    let len = user_acc.data_len();
    if len < USER_EXT_SIZE + oracle_hub::USER_POS_EXT_HDR_SIZE {
        return Err(err(E::BadAccount));
    }
    let hp = unsafe { user_acc.data_ptr().add(USER_EXT_SIZE) as *mut oracle_hub::UserPosExtHeader };
    let hdr = unsafe { &mut *hp };
    if hdr.magic != oracle_hub::USER_POS_EXT_MAGIC {
        return Err(err(E::BadAccount));
    }
    if on {
        hdr.flags |= USER_FLAG_HAS_COLLAT;
    } else {
        hdr.flags &= !USER_FLAG_HAS_COLLAT;
    }
    Ok(())
}

/// Strictly verify & load optional `(CollateralRegistry, UserCollat)` from `extras`.
/// - If `must_exist` (`USER_FLAG_HAS_COLLAT` is set), BOTH must be present and verified, else `E::BadAccount`!
/// - If `must_exist == false` and neither is passed, returns `Ok(None)` with zero overhead.
#[inline(never)]
pub(crate) fn load_verified_collat<'a>(
    pid: &Address,
    user_key: &Key,
    home_vault: &Key,
    expected_admin: Option<&Key>,
    extras: &'a [AccountView],
    must_exist: bool,
) -> Result<Option<(&'a CollateralRegistry, &'a UserCollat)>, ProgramError> {
    let mut reg_opt: Option<(&AccountView, &CollateralRegistry)> = None;
    let mut uc_opt: Option<(&AccountView, &UserCollat)> = None;

    for a in extras {
        if !a.owned_by(pid) {
            continue;
        }
        let d = disc_of(a);
        if d == DISC_COLLAT_REG && reg_opt.is_none() {
            let r: &CollateralRegistry = load_ref(a, pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
            reg_opt = Some((a, r));
        } else if d == DISC_USER_COLLAT && uc_opt.is_none() {
            let uc: &UserCollat = load_ref(a, pid, DISC_USER_COLLAT, USER_COLLAT_SIZE)?;
            uc_opt = Some((a, uc));
        }
    }

    match (reg_opt, uc_opt) {
        (None, None) => {
            if must_exist {
                Err(err(E::BadAccount))
            } else {
                Ok(None)
            }
        }
        (Some((reg_a, reg)), Some((_uc_a, uc))) => {
            if reg.home_vault != *home_vault || uc.user != *user_key || uc.registry != key(reg_a) {
                return Err(err(E::BadAccount));
            }
            if let Some(adm) = expected_admin {
                if reg.authority != *adm {
                    return Err(err(E::BadAccount));
                }
            }
            Ok(Some((reg, uc)))
        }
        _ => Err(err(E::BadAccount)),
    }
}

/// Evaluated RWA collateral contribution across all `MAX_COLLAT_ASSETS` slots.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CollatEval {
    /// Weighted collateral equity for IMR / new-risk / withdraw checks (`1e-6 USDC`)
    pub eq_imr: i128,
    /// Weighted collateral equity for MMR / liquidation checks (`1e-6 USDC`)
    pub eq_mmr: i128,
    /// Additional Wrong-Way IMR surcharge for same-asset perp longs (`1e-6 USDC`)
    pub wrong_way_imr: i128,
    /// Total gross unweighted collateral value (`1e-6 USDC`)
    pub gross_usd: u128,
}

/// Evaluate RWA collateral equity (`eq_imr`, `eq_mmr`) and Wrong-Way Risk IMR surcharge
/// across all active slots, applying notional-based Delta-Neutral Short Offset against paired
/// cross-margin perp positions (supports both 1:1 `SPYx <-> SP500` and ETF `GLDx <-> GOLD`).
///
/// `override_pos`: optional `(market_key, post_trade_base_lots)` used by `worst_ok_ext` so
/// opening a Delta-Neutral short immediately receives hedge credit and opening a Wrong-Way long
/// immediately pays the Wrong-Way IMR surcharge.
#[inline(never)]
pub(crate) fn evaluate_collat_equity(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    reg: &CollateralRegistry,
    uc: &UserCollat,
    mkts: &[AccountView],
    hub: Option<&oracle_hub::OracleHub>,
    nw: Now,
    need_fresh: bool,
    override_pos: Option<(&Key, i64)>,
) -> Result<CollatEval, ProgramError> {
    let mut out = CollatEval::default();
    let mut s = 0usize;
    while s < MAX_COLLAT_ASSETS {
        let raw = uc.raw_bal[s];
        if raw == 0 {
            s += 1;
            continue;
        }
        let asset = &reg.assets[s];
        if (asset.enabled & COLLAT_FLAG_ACTIVE) == 0 {
            s += 1;
            continue;
        }
        if need_fresh && nw.0.saturating_sub(asset.last_px_slot) > oracle_hub::HUB_TAKER_MAX_AGE_SLOTS {
            return Err(err(E::Stale));
        }
        let px_e6 = effective_collat_px_e6(asset);
        if px_e6 == 0 {
            return Err(err(E::Oracle));
        }
        let collat_usd = collat_gross_usd(raw, asset, px_e6).ok_or(err(E::Math))?;
        if collat_usd == 0 {
            s += 1;
            continue;
        }
        out.gross_usd = out.gross_usd.saturating_add(collat_usd);

        let weekend = (asset.enabled & COLLAT_FLAG_WEEKEND_MODE) != 0;
        let imr_w = if weekend {
            asset.imr_weight_bps.saturating_sub(asset.weekend_imr_cut_bps)
        } else {
            asset.imr_weight_bps
        } as u128;
        let mmr_w = asset.mmr_weight_bps as u128;
        let hedge_imr_w = if weekend {
            asset.hedge_imr_bps.saturating_sub(asset.weekend_imr_cut_bps / 2)
        } else {
            asset.hedge_imr_bps
        } as u128;
        let hedge_mmr_w = asset.hedge_mmr_bps as u128;

        // Look up paired cross-margin perp position for Delta-Neutral Short Offset & Wrong-Way surcharge
        let mut paired_base: i64 = 0;
        let mut paired_is_iso = false;
        if asset.paired_market != [0; 32] {
            if let Some(pi) = oracle_hub::pos_find_ext(u, ext, &asset.paired_market) {
                let p = oracle_hub::pos_ref(u, ext, pi);
                if (p.flags & POS_ISO) != 0 {
                    paired_is_iso = true;
                } else {
                    paired_base = p.base;
                }
            }
            if !paired_is_iso {
                if let Some((ov_mk, ov_base)) = override_pos {
                    if *ov_mk == asset.paired_market {
                        paired_base = ov_base;
                    }
                }
            }
        }

        if paired_base != 0 && !paired_is_iso && asset.paired_market != [0; 32] {
            let paired_mark = lookup_market_mark(pid, &asset.paired_market, mkts, hub, nw, need_fresh)?;
            let perp_nt_usd = mulf(paired_base.unsigned_abs() as i128, paired_mark) as u128;

            if paired_base < 0 {
                // Case A: Delta-Neutral Short Offset (Spot RWA + Perp Short cancel price gaps!)
                let hedged_usd = collat_usd.min(perp_nt_usd);
                let unhedged_usd = collat_usd - hedged_usd;
                let eq_i = (hedged_usd * hedge_imr_w + unhedged_usd * imr_w) / 10_000;
                let eq_m = (hedged_usd * hedge_mmr_w + unhedged_usd * mmr_w) / 10_000;
                out.eq_imr += eq_i as i128;
                out.eq_mmr += eq_m as i128;
            } else {
                // Case B: Wrong-Way Risk (Spot RWA + same-asset Perp Long!)
                out.eq_imr += (collat_usd * imr_w / 10_000) as i128;
                out.eq_mmr += (collat_usd * mmr_w / 10_000) as i128;
                let overlap_usd = collat_usd.min(perp_nt_usd);
                out.wrong_way_imr += bps_up(overlap_usd as i128, asset.wrong_way_bps as u64);
            }
        } else {
            // Case C: Unpaired or flat perp position -> base collateral weight
            out.eq_imr += (collat_usd * imr_w / 10_000) as i128;
            out.eq_mmr += (collat_usd * mmr_w / 10_000) as i128;
        }

        s += 1;
    }
    Ok(out)
}

#[inline]
fn lookup_market_mark(
    pid: &Address,
    mk: &Key,
    mkts: &[AccountView],
    hub: Option<&oracle_hub::OracleHub>,
    nw: Now,
    need_fresh: bool,
) -> Result<u64, ProgramError> {
    if let Ok(m) = find_market(pid, mk, mkts) {
        if need_fresh && stale(m, nw) {
            return Err(err(E::Stale));
        }
        return Ok(mark(m));
    }
    let h = hub.ok_or(err(E::BadAccount))?;
    let mut j = 0;
    while j < oracle_hub::HUB_MAX_MARKETS {
        let e = &h.entries[j];
        if e.active != 0 && e.market == *mk {
            if need_fresh && nw.0.saturating_sub(e.last_slot) > oracle_hub::HUB_TAKER_MAX_AGE_SLOTS {
                return Err(err(E::Stale));
            }
            return Ok(e.mark_px);
        }
        j += 1;
    }
    Err(err(E::Oracle))
}

// ============================================================================
// INSTRUCTIONS (IX 120 .. 126)
// ============================================================================

/// `IX_COLLAT_INIT_REG (120)`: Admin initializes the 4-slot `CollateralRegistry` bound to `home_vault`.
/// Accounts: `[admin(s), registry(w), market_or_pool_ref(r), ...optional(multisig)]`
/// Data: `[oracle_auth: 32 B, home_vault: 32 B]` (64 B)
#[inline(never)]
pub(crate) fn collat_init_reg(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 64 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[2], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let mut oracle_auth = [0u8; 32];
    oracle_auth.copy_from_slice(&d[0..32]);
    let mut home_vault = [0u8; 32];
    home_vault.copy_from_slice(&d[32..64]);
    if oracle_auth == [0; 32] || home_vault != m.vault {
        return Err(err(E::BadData));
    }
    let reg: &mut CollateralRegistry = load_init(&a[1], pid, COLLAT_REG_SIZE)?;
    reg.disc = DISC_COLLAT_REG;
    reg.authority = m.admin;
    reg.oracle_auth = oracle_auth;
    reg.home_vault = home_vault;
    reg.n_assets = 0;
    Ok(())
}

/// `IX_COLLAT_SET_ASSET (121)`: Admin registers or updates a collateral asset in slot `0..4`.
/// Accounts: `[admin(s), registry(w), mint(r), vault(r), vault_pda(r), token_program(r), ...optional(multisig)]`
/// Data (76 B):
///   `[0]`: slot (0..4)
///   `[1..33]`: paired_market (32 B; 0 for unpaired)
///   `[33..41]`: supply_cap_raw (u64 LE)
///   `[41..49]`: user_cap_raw (u64 LE)
///   `[49..57]`: auto_convert_min_debt (u64 LE)
///   `[57..59]`: imr_weight_bps (u16 LE; <= mmr_weight_bps <= 9500)
///   `[59..61]`: mmr_weight_bps (u16 LE)
///   `[61..63]`: hedge_imr_bps (u16 LE; <= hedge_mmr_bps <= 9600)
///   `[63..65]`: hedge_mmr_bps (u16 LE)
///   `[65..67]`: wrong_way_bps (u16 LE)
///   `[67..69]`: convert_disc_bps (u16 LE; 50..=1500)
///   `[69..71]`: weekend_imr_cut_bps (u16 LE)
///   `[71..73]`: auto_convert_debt_bps (u16 LE)
///   `[73]`: vault_bump (u8)
///   `[74]`: enabled (u8; COLLAT_FLAG_*)
///   `[75]`: reserved (u8)
#[inline(never)]
pub(crate) fn collat_set_asset(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 6 || d.len() < 76 {
        return Err(err(E::BadData));
    }
    let reg_key = key(&a[1]);
    let reg: &mut CollateralRegistry = load(&a[1], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    if !auth(pid, &reg.authority, a) {
        return Err(err(E::BadAccount));
    }
    let slot = d[0] as usize;
    if slot >= MAX_COLLAT_ASSETS {
        return Err(err(E::BadData));
    }

    let tp_key = key(&a[5]);
    let is_t22 = if tp_key == TOKEN_2022_ID_BYTES {
        true
    } else if tp_key == *pinocchio_token::ID.as_array() {
        false
    } else {
        return Err(err(E::TokenProgram));
    };

    let mint_key = key(&a[2]);
    let vault_key = key(&a[3]);
    let vault_pda_key = key(&a[4]);
    let vault_bump = d[73];
    let slot_byte = [slot as u8];
    let bump_arr = [vault_bump];
    let expected_pda = Address::create_program_address(
        &[b"collat_vault", &reg_key, &slot_byte, &bump_arr],
        pid,
    )
    .map_err(|_| err(E::BadAccount))?
    .to_bytes();
    if expected_pda != vault_pda_key {
        return Err(err(E::BadAccount));
    }

    let now_ts = clock()?.unix_timestamp;
    let mint_st = inspect_mint_account(&a[2], &mint_key, &tp_key, is_t22, now_ts)?;
    if mint_st.non_transferable || mint_st.default_frozen || mint_st.hook_active {
        return Err(err(E::Paused));
    }
    // Verify vault token account belongs to `token_program`, matches `mint`, and is owned by `vault_pda`!
    let _ = token_account_amount(&a[3], &tp_key, &mint_key, Some(&vault_pda_key))?;

    // Reject duplicate mint or vault across different collateral slots (prevents cap bypass)
    let mut i = 0usize;
    while i < MAX_COLLAT_ASSETS {
        if i != slot && reg.assets[i].mint != [0; 32] {
            if reg.assets[i].mint == mint_key || reg.assets[i].vault == vault_key {
                return Err(err(E::BadAccount));
            }
        }
        i += 1;
    }

    let mut paired_market = [0u8; 32];
    paired_market.copy_from_slice(&d[1..33]);
    let supply_cap_raw = u64::from_le_bytes(d[33..41].try_into().unwrap());
    let user_cap_raw = u64::from_le_bytes(d[41..49].try_into().unwrap());
    let auto_convert_min_debt = u64::from_le_bytes(d[49..57].try_into().unwrap());
    let imr_weight_bps = u16::from_le_bytes([d[57], d[58]]);
    let mmr_weight_bps = u16::from_le_bytes([d[59], d[60]]);
    let hedge_imr_bps = u16::from_le_bytes([d[61], d[62]]);
    let hedge_mmr_bps = u16::from_le_bytes([d[63], d[64]]);
    let wrong_way_bps = u16::from_le_bytes([d[65], d[66]]);
    let convert_disc_bps = u16::from_le_bytes([d[67], d[68]]);
    let weekend_imr_cut_bps = u16::from_le_bytes([d[69], d[70]]);
    let auto_convert_debt_bps = u16::from_le_bytes([d[71], d[72]]);
    let enabled = d[74];

    // Strict institutional risk parameter bounds
    if imr_weight_bps == 0
        || imr_weight_bps > mmr_weight_bps
        || mmr_weight_bps > 9_500
        || hedge_imr_bps < imr_weight_bps
        || hedge_imr_bps > hedge_mmr_bps
        || hedge_mmr_bps > 9_600
        || convert_disc_bps < 50
        || convert_disc_bps > 1_500
        || weekend_imr_cut_bps >= imr_weight_bps
        || wrong_way_bps > 5_000
        || user_cap_raw > supply_cap_raw
    {
        return Err(err(E::BadData));
    }

    let cur = &mut reg.assets[slot];
    // Never allow swapping mint/vault on a slot that already holds deposited user collateral!
    if cur.total_raw > 0 && (cur.mint != mint_key || cur.vault != vault_key || cur.token_program != tp_key) {
        return Err(err(E::Locked));
    }
    let was_uninit = cur.mint == [0; 32];
    cur.mint = mint_key;
    cur.token_program = tp_key;
    cur.vault = vault_key;
    cur.paired_market = paired_market;
    cur.supply_cap_raw = supply_cap_raw;
    cur.user_cap_raw = user_cap_raw;
    cur.scale_e9 = mint_st.scale_e9;
    cur.auto_convert_min_debt = auto_convert_min_debt;
    cur.imr_weight_bps = imr_weight_bps;
    cur.mmr_weight_bps = mmr_weight_bps;
    cur.hedge_imr_bps = hedge_imr_bps;
    cur.hedge_mmr_bps = hedge_mmr_bps;
    cur.wrong_way_bps = wrong_way_bps;
    cur.convert_disc_bps = convert_disc_bps;
    cur.weekend_imr_cut_bps = weekend_imr_cut_bps;
    cur.auto_convert_debt_bps = auto_convert_debt_bps;
    cur.decimals = mint_st.decimals;
    cur.vault_bump = vault_bump;
    cur.enabled = enabled;
    cur.is_token_2022 = if is_t22 { 1 } else { 0 };
    if was_uninit {
        reg.n_assets += 1;
    }
    Ok(())
}

/// `IX_COLLAT_SYNC_ORACLE (122)`: Authorized oracle/keeper updates `(oracle_px_e6, dex_twap_px_e6, weekend_mode)`
/// AND atomically refreshes Token-2022 `ScaledUiAmount` directly from the Mint account.
/// Accounts: `[oracle_or_admin(s), registry(w), mint(r)]`
/// Data (18 B): `[slot: u8, oracle_px_e6: u64 LE, dex_twap_px_e6: u64 LE, weekend_mode: u8]`
#[inline(never)]
pub(crate) fn collat_sync_oracle(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 18 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let reg: &mut CollateralRegistry = load(&a[1], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    let sk = key(&a[0]);
    if sk != reg.oracle_auth && sk != reg.authority {
        return Err(err(E::BadAccount));
    }
    let slot = d[0] as usize;
    if slot >= MAX_COLLAT_ASSETS {
        return Err(err(E::BadData));
    }
    let oracle_px_e6 = u64::from_le_bytes(d[1..9].try_into().unwrap());
    let dex_twap_px_e6 = u64::from_le_bytes(d[9..17].try_into().unwrap());
    let weekend_mode = d[17];
    if oracle_px_e6 == 0 || oracle_px_e6 > MAX_COLLAT_PX_E6 || dex_twap_px_e6 > MAX_COLLAT_PX_E6 {
        return Err(err(E::BadData));
    }

    let cl = clock()?;
    let asset = &mut reg.assets[slot];
    if asset.mint == [0; 32] {
        return Err(err(E::BadAccount));
    }
    let mint_st = inspect_mint_account(
        &a[2],
        &asset.mint,
        &asset.token_program,
        asset.is_token_2022 != 0,
        cl.unix_timestamp,
    )?;
    asset.scale_e9 = mint_st.scale_e9;
    asset.oracle_px_e6 = oracle_px_e6;
    asset.dex_twap_px_e6 = dex_twap_px_e6;
    asset.last_px_slot = cl.slot;
    if weekend_mode != 0 {
        asset.enabled |= COLLAT_FLAG_WEEKEND_MODE;
    } else {
        asset.enabled &= !COLLAT_FLAG_WEEKEND_MODE;
    }
    Ok(())
}

/// `IX_COLLAT_INIT_USER (123)`: Initialize a user's `UserCollat` PDA (`["collat", user_key]`)
/// bound to `(user, registry)`. If `user_collat` is unallocated (`data_len == 0`), creates and
/// allocates it via `SystemProgram` CPI (`invoke_signed`) — including 1-lamport pre-fund DoS immunity.
/// Accounts: `[authority(s,w), user(w), registry(r), user_collat(w), ...optional(system_program)]`
/// Data: `[bump: u8]` (1 B; PDA seeds = `["collat", user_key]`)
#[inline(never)]
pub(crate) fn collat_init_user(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.is_empty() || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let uk = key(&a[1]);
    let reg_k = key(&a[2]);
    let u: &mut User = load(&a[1], pid, DISC_USER, USER_SIZE)?;
    let reg: &CollateralRegistry = load_ref(&a[2], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    if u.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    if u.home_vault == [0; 32] {
        u.home_vault = reg.home_vault;
    } else if u.home_vault != reg.home_vault {
        return Err(err(E::Vault));
    }
    // Require UserPosExtHeader so `USER_FLAG_HAS_COLLAT` anti-omission flag can always be enforced!
    if a[1].data_len() < USER_EXT_SIZE + oracle_hub::USER_POS_EXT_HDR_SIZE {
        return Err(err(E::BadAccount));
    }
    {
        let hp = unsafe { a[1].borrow_unchecked().as_ptr().add(USER_EXT_SIZE) };
        let hdr = unsafe { &*(hp as *const oracle_hub::UserPosExtHeader) };
        if hdr.magic != oracle_hub::USER_POS_EXT_MAGIC {
            return Err(err(E::BadAccount));
        }
    }
    let bump = d[0];
    let bump_arr = [bump];
    let expected_uc = Address::create_program_address(&[b"collat", &uk, &bump_arr], pid)
        .map_err(|_| err(E::BadAccount))?
        .to_bytes();
    if expected_uc != key(&a[3]) {
        return Err(err(E::BadAccount));
    }

    // Allocate UserCollat PDA on-chain via SystemProgram CPI if not yet created (handles 1-lamport DoS too!)
    if a[3].data_len() == 0 {
        if a.len() < 5 || key(&a[4]) != [0u8; 32] {
            return Err(err(E::BadAccount));
        }
        let rent_lam = pinocchio::sysvars::rent::Rent::get()?.try_minimum_balance(USER_COLLAT_SIZE)?;
        let cur_lam = a[3].lamports();
        let seeds = [
            Seed::from(b"collat".as_slice()),
            Seed::from(&uk),
            Seed::from(&bump_arr),
        ];
        if cur_lam == 0 {
            let mut ix_data = [0u8; 52];
            ix_data[0..4].copy_from_slice(&0u32.to_le_bytes()); // CreateAccount
            ix_data[4..12].copy_from_slice(&rent_lam.to_le_bytes());
            ix_data[12..20].copy_from_slice(&(USER_COLLAT_SIZE as u64).to_le_bytes());
            ix_data[20..52].copy_from_slice(pid.as_ref());
            let accts = [
                InstructionAccount::writable_signer(a[0].address()),
                InstructionAccount::writable_signer(a[3].address()),
            ];
            let ix = InstructionView { program_id: a[4].address(), accounts: &accts, data: &ix_data };
            pinocchio::cpi::invoke_signed(&ix, &[&a[0], &a[3]], &[Signer::from(&seeds)])?;
        } else {
            // Defeat 1-lamport pre-fund PDA DoS: Transfer top-up + Allocate + Assign
            if cur_lam < rent_lam {
                let topup = rent_lam - cur_lam;
                let mut td = [0u8; 12];
                td[0..4].copy_from_slice(&2u32.to_le_bytes()); // Transfer
                td[4..12].copy_from_slice(&topup.to_le_bytes());
                let taccts = [
                    InstructionAccount::writable_signer(a[0].address()),
                    InstructionAccount::writable(a[3].address()),
                ];
                let tix = InstructionView { program_id: a[4].address(), accounts: &taccts, data: &td };
                pinocchio::cpi::invoke(&tix, &[&a[0], &a[3]])?;
            }
            let mut ad = [0u8; 12];
            ad[0..4].copy_from_slice(&8u32.to_le_bytes()); // Allocate
            ad[4..12].copy_from_slice(&(USER_COLLAT_SIZE as u64).to_le_bytes());
            let aaccts = [InstructionAccount::writable_signer(a[3].address())];
            let aix = InstructionView { program_id: a[4].address(), accounts: &aaccts, data: &ad };
            pinocchio::cpi::invoke_signed(&aix, &[&a[3]], &[Signer::from(&seeds)])?;

            let mut sd = [0u8; 36];
            sd[0..4].copy_from_slice(&1u32.to_le_bytes()); // Assign
            sd[4..36].copy_from_slice(pid.as_ref());
            let six = InstructionView { program_id: a[4].address(), accounts: &aaccts, data: &sd };
            pinocchio::cpi::invoke_signed(&six, &[&a[3]], &[Signer::from(&seeds)])?;
        }
    }

    let uc: &mut UserCollat = load_init(&a[3], pid, USER_COLLAT_SIZE)?;
    uc.disc = DISC_USER_COLLAT;
    uc.user = uk;
    uc.registry = reg_k;
    uc.raw_bal = [0; MAX_COLLAT_ASSETS];
    uc.bump = bump;
    Ok(())
}

/// `IX_COLLAT_DEPOSIT (124)`: Deposit RWA/stock collateral (SPL Token or Token-2022) into protocol vault.
/// Enforces live `ScaledUiAmount` sync, `Pausable`/`TransferHook` fail-closed guards,
/// actual vault balance delta accounting (`bal_after - bal_before`), and per-user/global caps.
/// Accounts: `[authority(s), user(w), registry(w), user_collat(w), mint(r), vault(w), src_token(w), token_program(r)]`
/// Data (9 B): `[slot: u8, amount: u64 LE]`
#[inline(never)]
pub(crate) fn collat_deposit(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 8 || d.len() < 9 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let slot = d[0] as usize;
    let amt = u64::from_le_bytes(d[1..9].try_into().unwrap());
    if slot >= MAX_COLLAT_ASSETS || amt == 0 {
        return Err(err(E::BadData));
    }

    let uk = key(&a[1]);
    let reg_k = key(&a[2]);
    let u_home_vault = {
        let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
        if u.authority != key(&a[0]) {
            return Err(err(E::BadAccount));
        }
        u.home_vault
    };
    let reg: &mut CollateralRegistry = load(&a[2], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    let uc: &mut UserCollat = load(&a[3], pid, DISC_USER_COLLAT, USER_COLLAT_SIZE)?;
    if uc.user != uk || uc.registry != reg_k || u_home_vault != reg.home_vault {
        return Err(err(E::BadAccount));
    }

    let cl = clock()?;
    let (mint_k, tp_k, vault_k, dec, supply_cap, user_cap, cur_total) = {
        let asset = &mut reg.assets[slot];
        if (asset.enabled & COLLAT_FLAG_ACTIVE) == 0 || (asset.enabled & COLLAT_FLAG_DEPOSIT_PAUSED) != 0 {
            return Err(err(E::Paused));
        }
        if key(&a[5]) != asset.vault || key(&a[7]) != asset.token_program {
            return Err(err(E::BadAccount));
        }
        let mint_st = inspect_mint_account(
            &a[4],
            &asset.mint,
            &asset.token_program,
            asset.is_token_2022 != 0,
            cl.unix_timestamp,
        )?;
        // Fail closed on deposits if issuer paused token or enabled hostile extensions!
        if mint_st.paused || mint_st.hook_active || mint_st.non_transferable || mint_st.default_frozen {
            return Err(err(E::Paused));
        }
        asset.scale_e9 = mint_st.scale_e9;
        (
            asset.mint,
            asset.token_program,
            asset.vault,
            asset.decimals,
            asset.supply_cap_raw,
            asset.user_cap_raw,
            asset.total_raw,
        )
    };
    let _ = vault_k;

    let bal_before = token_account_amount(&a[5], &tp_k, &mint_k, None)?;
    cpi_transfer_checked(&a[7], &a[6], &a[4], &a[5], &a[0], amt, dec, &[])?;
    let bal_after = token_account_amount(&a[5], &tp_k, &mint_k, None)?;
    let actual = bal_after.checked_sub(bal_before).ok_or(err(E::Math))?;
    if actual == 0 {
        return Err(err(E::BadData));
    }

    let new_user_bal = uc.raw_bal[slot].checked_add(actual).ok_or(err(E::Math))?;
    let new_total = cur_total.checked_add(actual).ok_or(err(E::Math))?;
    if (user_cap != 0 && new_user_bal > user_cap) || (supply_cap != 0 && new_total > supply_cap) {
        return Err(err(E::Cap));
    }

    uc.raw_bal[slot] = new_user_bal;
    reg.assets[slot].total_raw = new_total;
    set_user_collat_flag(&a[1], true)?;
    Ok(())
}

/// `IX_COLLAT_WITHDRAW (125)`: Withdraw RWA collateral from protocol vault after full cross-margin
/// no-profit health verification (`u.cash >= 0`, `eq_np_imr >= im + grid_im`).
/// Accounts:
/// `[0] authority(s)`, `[1] user(w)`, `[2] registry(w)`, `[3] user_collat(w)`, `[4] mint(r)`,
/// `[5] vault(w)`, `[6] dst_token(w)`, `[7] vault_pda(r)`, `[8] token_program(r)`, `[9] market_ref(r)`,
/// `[10..] ...optional(OracleHub, shards/grid_books/extra_markets)`
/// Data (9 B): `[slot: u8, amount: u64 LE]`
#[inline(never)]
pub(crate) fn collat_withdraw(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 10 || d.len() < 9 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let slot = d[0] as usize;
    let amt = u64::from_le_bytes(d[1..9].try_into().unwrap());
    if slot >= MAX_COLLAT_ASSETS || amt == 0 {
        return Err(err(E::BadData));
    }

    let uk = key(&a[1]);
    let reg_k = key(&a[2]);
    let (u, mut ext, ext_pos) = oracle_hub::load_user_full(&a[1], pid)?;
    if u.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let m: &Market = load_ref(&a[9], pid, DISC_MARKET, MARKET_SIZE)?;
    home(u, m)?;

    let reg: &mut CollateralRegistry = load(&a[2], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    let uc: &mut UserCollat = load(&a[3], pid, DISC_USER_COLLAT, USER_COLLAT_SIZE)?;
    if uc.user != uk || uc.registry != reg_k || reg.authority != m.admin || reg.home_vault != m.vault {
        return Err(err(E::BadAccount));
    }
    if uc.raw_bal[slot] < amt || reg.assets[slot].total_raw < amt {
        return Err(err(E::Margin));
    }

    let cl = clock()?;
    let nw: Now = (cl.slot, cl.unix_timestamp);
    if u.triggers.iter().any(|t| committed(t, cl.slot)) {
        return Err(err(E::Locked));
    }

    // Sync live ScaledUiAmount from Mint before valuing post-withdrawal collateral
    let (tp_k, mint_k, vault_bump, dec) = {
        let asset = &mut reg.assets[slot];
        if key(&a[5]) != asset.vault || key(&a[8]) != asset.token_program {
            return Err(err(E::BadAccount));
        }
        let mint_st = inspect_mint_account(
            &a[4],
            &asset.mint,
            &asset.token_program,
            asset.is_token_2022 != 0,
            cl.unix_timestamp,
        )?;
        if mint_st.paused || mint_st.hook_active || mint_st.non_transferable {
            return Err(err(E::Paused));
        }
        asset.scale_e9 = mint_st.scale_e9;
        (asset.token_program, asset.mint, asset.vault_bump, asset.decimals)
    };
    let slot_byte = [slot as u8];
    let bump_arr = [vault_bump];
    let expected_pda = Address::create_program_address(
        &[b"collat_vault", &reg_k, &slot_byte, &bump_arr],
        pid,
    )
    .map_err(|_| err(E::BadAccount))?
    .to_bytes();
    if expected_pda != key(&a[7]) {
        return Err(err(E::BadAccount));
    }

    // Complete view + funding + GridBook open-order IMR verification
    let extras = &a[9..];
    let hub_ref = if extras.len() > 1 {
        oracle_hub::load_trusted_hub(&extras[1..], pid, m)?
    } else {
        None
    };
    claim_all(pid, u, &mut ext, &uk, &extras[1..])?;
    complete_view(pid, u, ext.as_deref(), &uk, extras, None)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, extras, hub_ref.is_some())?;
    let mut grid_im: i128 = 0;
    grid_book::verify_grid_withdraw(pid, u, ext_pos, &uk, extras, &mut grid_im)?;

    // Cannot withdraw RWA collateral while carrying negative USDC cash debt!
    if u.cash < 0 {
        return Err(err(E::Margin));
    }

    // Apply post-withdrawal collateral balance and verify no-profit cross-margin health
    uc.raw_bal[slot] -= amt;
    reg.assets[slot].total_raw -= amt;
    let remaining_any = uc.raw_bal.iter().any(|&b| b > 0);

    let (eq_base, im_base) = oracle_hub::health_np_ext_inner(pid, u, ext_pos, extras, hub_ref, nw)?;
    let ce = if remaining_any {
        evaluate_collat_equity(pid, u, ext_pos, reg, uc, extras, hub_ref, nw, true, None)?
    } else {
        CollatEval::default()
    };
    let eq_total = eq_base + ce.eq_imr;
    let im_total = im_base + grid_im + ce.wrong_way_imr;
    if eq_total < im_total || eq_total < 0 {
        return Err(err(E::Margin));
    }
    // End borrows of User/UserExt/Pos before writing UserPosExtHeader.flags
    let _ = (u, ext, ext_pos);

    if !remaining_any {
        set_user_collat_flag(&a[1], false)?;
    }

    let _ = (tp_k, mint_k);
    let seeds = [
        Seed::from(b"collat_vault".as_slice()),
        Seed::from(&reg_k),
        Seed::from(&slot_byte),
        Seed::from(&bump_arr),
    ];
    cpi_transfer_checked(
        &a[8],
        &a[5],
        &a[4],
        &a[6],
        &a[7],
        amt,
        dec,
        &[Signer::from(&seeds)],
    )
}

/// `IX_COLLAT_CONVERT (126)`: Permissionless, `Pausable`-immune RWA collateral conversion liquidation!
///
/// Liquidator deposits USDC (`usdc_repay`) directly into `home_vault` (curing victim's negative
/// `u.cash` or MMR breach) and receives discounted RWA collateral via internal `UserCollat` ledger
/// transfer (`victim_collat.raw_bal[slot] -= seized_raw`, `liq_collat.raw_bal[slot] += seized_raw`).
/// ZERO Token-2022 CPI runs during conversion — completely immune to issuer pause/halts!
///
/// Accounts:
/// `[0] liquidator_signer(s)`, `[1] victim_user(w)`, `[2] registry(r)`, `[3] victim_collat(w)`,
/// `[4] liq_user(w)`, `[5] liq_collat(w)`, `[6] market_ref(r)`, `[7] home_vault(w)`,
/// `[8] liq_usdc_src(w)`, `[9] spl_token_program(r)`, `[10..] ...optional(OracleHub, extra_markets)`
/// Data (9 B): `[slot: u8, max_usdc_repay: u64 LE]`
#[inline(never)]
pub(crate) fn collat_convert(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 10 || d.len() < 9 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let slot = d[0] as usize;
    let max_usdc_repay = u64::from_le_bytes(d[1..9].try_into().unwrap());
    if slot >= MAX_COLLAT_ASSETS || max_usdc_repay == 0 {
        return Err(err(E::BadData));
    }
    if a[9].address() != &pinocchio_token::ID {
        return Err(err(E::TokenProgram));
    }

    let vk = key(&a[1]);
    let lk = key(&a[4]);
    let reg_k = key(&a[2]);
    if vk == lk {
        return Err(err(E::BadAccount));
    }

    let (v_user, v_ext_pos) = oracle_hub::load_user_with_pos(&a[1], pid)?;
    let l_user: &User = load_ref(&a[4], pid, DISC_USER, USER_SIZE)?;
    if l_user.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }

    let reg: &CollateralRegistry = load_ref(&a[2], pid, DISC_COLLAT_REG, COLLAT_REG_SIZE)?;
    let v_uc: &mut UserCollat = load(&a[3], pid, DISC_USER_COLLAT, USER_COLLAT_SIZE)?;
    let l_uc: &mut UserCollat = load(&a[5], pid, DISC_USER_COLLAT, USER_COLLAT_SIZE)?;
    let m: &Market = load_ref(&a[6], pid, DISC_MARKET, MARKET_SIZE)?;
    home(v_user, m)?;
    if reg.authority != m.admin
        || reg.home_vault != m.vault
        || key(&a[7]) != m.vault
        || key(&a[7]) == key(&a[8])
        || v_uc.user != vk
        || v_uc.registry != reg_k
        || l_uc.user != lk
        || l_uc.registry != reg_k
    {
        return Err(err(E::BadAccount));
    }

    let asset = &reg.assets[slot];
    if (asset.enabled & COLLAT_FLAG_ACTIVE) == 0 || v_uc.raw_bal[slot] == 0 {
        return Err(err(E::BadData));
    }

    let cl = clock()?;
    let nw: Now = (cl.slot, cl.unix_timestamp);
    if cl.slot.saturating_sub(asset.last_px_slot) > oracle_hub::HUB_TAKER_MAX_AGE_SLOTS {
        return Err(err(E::Stale));
    }

    let extras = &a[6..];
    let hub_ref = if a.len() > 10 {
        oracle_hub::load_trusted_hub(&a[10..], pid, m)?
    } else {
        None
    };
    oracle_hub::settle_funding_ext(pid, v_user, v_ext_pos, extras, hub_ref.is_some())?;

    // Evaluate victim health WITH RWA collateral to determine eligibility!
    let ce = evaluate_collat_equity(pid, v_user, v_ext_pos, reg, v_uc, extras, hub_ref, nw, true, None)?;
    let (eq_base, _im_base, mm_base) =
        oracle_hub::cross_health_base_ext(pid, v_user, v_ext_pos, extras, hub_ref, nw, true)?;
    let eq_mmr = eq_base + ce.eq_mmr;

    let has_open_pos = has_any_open_cross_pos(v_user, v_ext_pos);
    let neg_cash: u64 = if v_user.cash < 0 {
        (-v_user.cash) as u64
    } else {
        0
    };
    let debt_bps_trig = if asset.auto_convert_debt_bps > 0 && ce.gross_usd > 0 {
        (neg_cash as u128) * 10_000 >= ce.gross_usd * (asset.auto_convert_debt_bps as u128)
    } else {
        false
    };
    let debt_triggered = neg_cash > 0
        && ((asset.auto_convert_min_debt > 0 && neg_cash >= asset.auto_convert_min_debt)
            || debt_bps_trig
            || !has_open_pos);
    let mmr_breached = eq_mmr < mm_base;

    if !debt_triggered && !mmr_breached {
        return Err(err(E::NotLiquidatable));
    }

    // Conversion price = min(oracle, dex_twap) * (1 - convert_disc_bps / 10000)
    // Circuit breaker: reject >50% DEX flash-crash divergence below TradFi oracle during conversion
    // so a transient DEX spike or fat-finger TWAP cannot wipe out victims at 90% off!
    let px_e6 = effective_collat_px_e6(asset);
    if px_e6 == 0 || asset.scale_e9 == 0 || asset.oracle_px_e6 == 0 {
        return Err(err(E::Oracle));
    }
    if px_e6 < asset.oracle_px_e6 / 2 {
        return Err(err(E::Oracle));
    }
    let fill_px_e6: u128 =
        (px_e6 as u128) * (10_000u128.saturating_sub(asset.convert_disc_bps as u128)) / 10_000;
    if fill_px_e6 == 0 {
        return Err(err(E::Oracle));
    }

    // Cap conversion amount:
    // - If curing negative cash only (account still above MMR), repay at most `neg_cash`.
    // - If MMR breached & bankrupt (`eq_mmr <= 0`), allow repaying up to full collateral value.
    // - If MMR breached & solvent (`eq_mmr > 0`), cap to `max(neg_cash, deficit_restore_cap)` so a
    //   tiny $100 MMR shortfall cannot predaciously liquidate 100% of a $100k RWA position.
    let max_needed_usdc: u64 = if mmr_breached {
        if eq_mmr <= 0 {
            max_usdc_repay
        } else {
            let deficit = (mm_base - eq_mmr) as u128;
            // Net MMR equity gained per 1 USDC repaid is roughly `1 - mmr_w/(1-disc) >= 500 bps`.
            let gain_bps = 10_000u128
                .saturating_sub(asset.mmr_weight_bps as u128)
                .max(500);
            // Restore shortfall + 25% buffer (minimum $500 floor so tiny accounts clear in 1 TX)
            let restore_u128 = (deficit.saturating_mul(12_500) / gain_bps).max(500_000_000);
            let restore_u64 = u64::try_from(restore_u128).unwrap_or(u64::MAX);
            max_usdc_repay.min(neg_cash.max(restore_u64))
        }
    } else {
        max_usdc_repay.min(neg_cash)
    };
    if max_needed_usdc == 0 {
        return Err(err(E::BadData));
    }

    // Floor division strictly favors victim/protocol (defeats max_usdc_repay=1 dust rounding drain!)
    let dec_mul = pow10_u128(asset.decimals);
    let denom = fill_px_e6.checked_mul(asset.scale_e9 as u128).ok_or(err(E::Math))?;
    let want_raw_u128 = (max_needed_usdc as u128)
        .checked_mul(dec_mul)
        .ok_or(err(E::Math))?
        .checked_mul(SCALE_E9 as u128)
        .ok_or(err(E::Math))?
        / denom;

    let avail_raw = v_uc.raw_bal[slot];
    let (seized_raw, usdc_repay): (u64, u64) = if want_raw_u128 <= avail_raw as u128 {
        (want_raw_u128 as u64, max_needed_usdc)
    } else {
        // Victim holds fewer tokens than requested -> seize full slot and pay exact discounted value!
        let exact_usdc = (avail_raw as u128)
            .checked_mul(asset.scale_e9 as u128)
            .ok_or(err(E::Math))?
            / (SCALE_E9 as u128);
        let pay = exact_usdc
            .checked_mul(fill_px_e6)
            .ok_or(err(E::Math))?
            / dec_mul;
        if pay == 0 {
            return Err(err(E::BadData));
        }
        (avail_raw, u64::try_from(pay).map_err(|_| err(E::Math))?)
    };
    if seized_raw == 0 || usdc_repay == 0 {
        return Err(err(E::BadData));
    }

    // 1. Liquidator deposits real USDC into `home_vault` with exact vault balance delta verification
    let spl_prog = *pinocchio_token::ID.as_array();
    let v_before = token_account_amount(&a[7], &spl_prog, &m.mint, None)?;
    pinocchio_token::instructions::Transfer::new(&a[8], &a[7], &a[0], usdc_repay)
        .invoke_with_program(a[9].address())?;
    let v_after = token_account_amount(&a[7], &spl_prog, &m.mint, None)?;
    let actual_usdc = v_after.checked_sub(v_before).ok_or(err(E::Math))?;
    if actual_usdc != usdc_repay {
        return Err(err(E::Vault));
    }

    // 2. Credit victim's USDC cash and transfer RWA collateral claim internally between UserCollat PDAs
    v_user.cash = i64c(v_user.cash as i128 + usdc_repay as i128)?;
    let _ = (v_user, v_ext_pos, l_user);
    v_uc.raw_bal[slot] -= seized_raw;
    l_uc.raw_bal[slot] = l_uc.raw_bal[slot].checked_add(seized_raw).ok_or(err(E::Math))?;

    // Maintain USER_FLAG_HAS_COLLAT accurately on both victim and liquidator!
    if !v_uc.raw_bal.iter().any(|&b| b > 0) {
        set_user_collat_flag(&a[1], false)?;
    }
    set_user_collat_flag(&a[4], true)?;

    Ok(())
}

#[inline]
fn has_any_open_cross_pos(u: &User, ext: &[Pos]) -> bool {
    for p in u.pos.iter() {
        if p.market == [0; 32] {
            break;
        }
        if (p.flags & POS_ISO) == 0 && (p.base != 0 || p.bid_open != 0 || p.ask_open != 0) {
            return true;
        }
    }
    for p in ext.iter() {
        if p.market != [0; 32]
            && (p.flags & POS_ISO) == 0
            && (p.base != 0 || p.bid_open != 0 || p.ask_open != 0)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ieee754_scaled_ui_amount_matches_live_mainnet_xstocks() {
        // Live Mainnet SPYx multiplier: 1.007474126658766
        let spyx_f64: f64 = 1.007474126658766;
        assert_eq!(f64_bits_to_scale_e9(spyx_f64.to_bits()), Some(1_007_474_126));

        // Live Mainnet NVDAx multiplier: 1.0028200945446666
        let nvdax_f64: f64 = 1.0028200945446666;
        assert_eq!(f64_bits_to_scale_e9(nvdax_f64.to_bits()), Some(1_002_820_094));

        // Exact 1.0x and 2.0x (stock split)
        assert_eq!(f64_bits_to_scale_e9(1.0f64.to_bits()), Some(1_000_000_000));
        assert_eq!(f64_bits_to_scale_e9(2.0f64.to_bits()), Some(2_000_000_000));

        // Reject invalid / hostile multipliers
        assert_eq!(f64_bits_to_scale_e9(0.0f64.to_bits()), None);
        assert_eq!(f64_bits_to_scale_e9((-1.0f64).to_bits()), None);
        assert_eq!(f64_bits_to_scale_e9(f64::NAN.to_bits()), None);
        assert_eq!(f64_bits_to_scale_e9(f64::INFINITY.to_bits()), None);
        assert_eq!(f64_bits_to_scale_e9(5000.0f64.to_bits()), None);
    }
}
