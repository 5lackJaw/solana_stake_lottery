use anchor_lang::prelude::*;
use anchor_lang::solana_program::hash::hashv;
use anchor_lang::solana_program::program::invoke_signed;
use anchor_lang::solana_program::system_instruction;

declare_id!("GCN4sh9U7noVtX2TyckS8JQa61foeTmnF4AdxURPM3MH");

const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
const TICKET_SCALE_LAMPORTS: u64 = 1_000_000; // 0.001 SOL increments for sqrt to avoid zero tickets on tiny stakes.
const SECONDS_PER_YEAR: i64 = 31_536_000; // 365d
const JACKPOT_GROWTH_BPS_PER_DAY: u16 = 50; // 0.5% additive chance each day until capped.

#[program]
pub mod lotto_vault {
    use super::*;

    pub fn initialize_config(ctx: Context<InitializeConfig>, params: InitConfigParams) -> Result<()> {
        let cfg = &mut ctx.accounts.global_config;
        cfg.bump = *ctx.bumps.get("global_config").ok_or(ErrorCode::BumpNotFound)?;
        cfg.admin = ctx.accounts.admin.key();
        cfg.apy_bps = params.apy_bps;
        cfg.fee_bps = params.fee_bps;
        cfg.daily_prize_bps = params.daily_prize_bps;
        cfg.jackpot_bps = params.jackpot_bps;
        cfg.min_lock_seconds = params.min_lock_seconds;
        cfg.early_unstake_penalty_bps = params.early_unstake_penalty_bps;
        cfg.last_yield_timestamp = Clock::get()?.unix_timestamp;
        cfg.jackpot_pool_lamports = 0;
        cfg.house_fee_lamports = 0;
        cfg.cumulative_prize_lamports = 0;
        cfg.cumulative_jackpot_payouts = 0;
        cfg.days_since_last_jackpot = 0;
        cfg.base_jackpot_chance_bps = params.base_jackpot_chance_bps;
        cfg.max_jackpot_chance_bps = params.max_jackpot_chance_bps;
        cfg.jackpot_carryover_bps = params.jackpot_carryover_bps;
        cfg.rng_seed = params.initial_rng_seed.unwrap_or(Clock::get()?.slot);

        let vault = &mut ctx.accounts.vault;
        vault.bump = *ctx.bumps.get("vault").ok_or(ErrorCode::BumpNotFound)?;
        vault.vault_authority = vault.key();
        vault.total_staked_lamports = 0;

        let draw_state = &mut ctx.accounts.daily_draw_state;
        draw_state.bump = *ctx.bumps.get("daily_draw_state").ok_or(ErrorCode::BumpNotFound)?;
        draw_state.last_draw_timestamp = Clock::get()?.unix_timestamp;
        draw_state.draw_index = 0;
        draw_state.total_active_users = 0;

        Ok(())
    }

    pub fn stake_sol(ctx: Context<StakeSol>, amount_lamports: u64) -> Result<()> {
        require!(amount_lamports > 0, ErrorCode::InvalidAmount);

        let cfg = &ctx.accounts.global_config;
        let vault = &mut ctx.accounts.vault;
        let user = &ctx.accounts.user;
        let user_stake = &mut ctx.accounts.user_stake;

        // Move lamports into the vault.
        let ix = system_instruction::transfer(&user.key(), &vault.key(), amount_lamports);
        let accs = [
            ctx.accounts.user.to_account_info(),
            vault.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
        ];
        anchor_lang::solana_program::program::invoke(&ix, &accs)?;

        // Initialize user stake if needed.
        if user_stake.user == Pubkey::default() {
            user_stake.bump = *ctx.bumps.get("user_stake").ok_or(ErrorCode::BumpNotFound)?;
            user_stake.user = user.key();
            user_stake.has_received_bonus = false;
            user_stake.bonus_multiplier_bps = 10_000; // 1x default
            user_stake.last_stake_ts = 0;
            user_stake.last_unstake_ts = 0;
            user_stake.staked_lamports = 0;
            user_stake.tickets_cached = 0;
        }

        // One-time bonus roll.
        if !user_stake.has_received_bonus {
            let bonus = draw_bonus_multiplier(cfg, user_stake, Clock::get()?.slot)?;
            user_stake.bonus_multiplier_bps = bonus;
            user_stake.has_received_bonus = true;
        }

        user_stake.staked_lamports = user_stake
            .staked_lamports
            .checked_add(amount_lamports)
            .ok_or(ErrorCode::MathOverflow)?;
        user_stake.last_stake_ts = Clock::get()?.unix_timestamp;
        user_stake.tickets_cached = calculate_tickets(user_stake.staked_lamports, user_stake.bonus_multiplier_bps);

        vault.total_staked_lamports = vault
            .total_staked_lamports
            .checked_add(amount_lamports)
            .ok_or(ErrorCode::MathOverflow)?;

        emit!(StakeEvent {
            user: user.key(),
            amount: amount_lamports,
            bonus_multiplier_bps: user_stake.bonus_multiplier_bps,
            new_stake: user_stake.staked_lamports,
            tickets: user_stake.tickets_cached,
        });

        Ok(())
    }

    pub fn unstake_sol(ctx: Context<UnstakeSol>, amount_lamports: u64) -> Result<()> {
        require!(amount_lamports > 0, ErrorCode::InvalidAmount);

        let cfg = &mut ctx.accounts.global_config;
        let vault = &mut ctx.accounts.vault;
        let user = &ctx.accounts.user;
        let user_stake = &mut ctx.accounts.user_stake;

        require!(
            user_stake.staked_lamports >= amount_lamports,
            ErrorCode::InsufficientStake
        );

        let now = Clock::get()?.unix_timestamp;
        let mut penalty = 0u64;
        if user_stake.last_stake_ts > 0
            && now - user_stake.last_stake_ts < cfg.min_lock_seconds
            && cfg.early_unstake_penalty_bps > 0
        {
            penalty = amount_lamports
                .checked_mul(cfg.early_unstake_penalty_bps as u64)
                .ok_or(ErrorCode::MathOverflow)?
                / 10_000;
            cfg.jackpot_pool_lamports = cfg
                .jackpot_pool_lamports
                .checked_add(penalty)
                .ok_or(ErrorCode::MathOverflow)?;
        }

        let amount_after_penalty = amount_lamports
            .checked_sub(penalty)
            .ok_or(ErrorCode::MathOverflow)?;

        // Transfer lamports back to user from the vault PDA.
        let seeds: &[&[u8]] = &[
            b"vault",
            cfg.key().as_ref(),
            &[vault.bump],
        ];
        let transfer_ix = system_instruction::transfer(&vault.key(), &user.key(), amount_after_penalty);
        let accs = [
            vault.to_account_info(),
            user.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
        ];
        invoke_signed(&transfer_ix, &accs, &[seeds])?;

        vault.total_staked_lamports = vault
            .total_staked_lamports
            .checked_sub(amount_lamports)
            .ok_or(ErrorCode::MathOverflow)?;
        user_stake.staked_lamports = user_stake
            .staked_lamports
            .checked_sub(amount_lamports)
            .ok_or(ErrorCode::MathOverflow)?;
        user_stake.last_unstake_ts = now;
        user_stake.tickets_cached = calculate_tickets(user_stake.staked_lamports, user_stake.bonus_multiplier_bps);

        emit!(UnstakeEvent {
            user: user.key(),
            requested_amount: amount_lamports,
            penalty,
            returned_amount: amount_after_penalty,
            remaining_stake: user_stake.staked_lamports,
            tickets: user_stake.tickets_cached,
        });

        Ok(())
    }

    pub fn run_daily_draw(ctx: Context<RunDailyDraw>) -> Result<()> {
        let cfg = &mut ctx.accounts.global_config;
        let vault = &mut ctx.accounts.vault;
        let draw_state = &mut ctx.accounts.daily_draw_state;
        let admin = &ctx.accounts.admin;
        require_keys_eq!(cfg.admin, admin.key(), ErrorCode::Unauthorized);

        let clock = Clock::get()?;
        let elapsed = clock
            .unix_timestamp
            .checked_sub(cfg.last_yield_timestamp)
            .ok_or(ErrorCode::MathOverflow)?;
        require!(elapsed >= 0, ErrorCode::InvalidElapsedTime);

        let virtual_yield = compute_virtual_yield(vault.total_staked_lamports, cfg.apy_bps, elapsed as u64);
        let daily_prize_pool = (virtual_yield as u128)
            .checked_mul(cfg.daily_prize_bps as u128)
            .ok_or(ErrorCode::MathOverflow)? / 10_000u128;
        let jackpot_increment = (virtual_yield as u128)
            .checked_mul(cfg.jackpot_bps as u128)
            .ok_or(ErrorCode::MathOverflow)? / 10_000u128;
        let house_fee = (virtual_yield as u128)
            .checked_mul(cfg.fee_bps as u128)
            .ok_or(ErrorCode::MathOverflow)? / 10_000u128;

        cfg.jackpot_pool_lamports = cfg
            .jackpot_pool_lamports
            .checked_add(jackpot_increment as u64)
            .ok_or(ErrorCode::MathOverflow)?;
        cfg.house_fee_lamports = cfg
            .house_fee_lamports
            .checked_add(house_fee as u64)
            .ok_or(ErrorCode::MathOverflow)?;
        cfg.cumulative_prize_lamports = cfg
            .cumulative_prize_lamports
            .checked_add(daily_prize_pool as u64)
            .ok_or(ErrorCode::MathOverflow)?;
        cfg.last_yield_timestamp = clock.unix_timestamp;

        // Collect user stakes from remaining accounts.
        let mut user_entries: Vec<(Pubkey, u64)> = Vec::new();
        for account_info in ctx.remaining_accounts.iter() {
            let stake: Account<UserStake> = Account::try_from(account_info)?;
            if stake.tickets_cached > 0 {
                user_entries.push((stake.user, stake.tickets_cached));
            }
        }

        let total_tickets: u64 = user_entries
            .iter()
            .try_fold(0u64, |acc, (_, t)| acc.checked_add(*t))
            .ok_or(ErrorCode::MathOverflow)?;

        // Winner selection
        let mut winners: Vec<WinnerPayout> = Vec::new();
        if total_tickets > 0 && daily_prize_pool > 0 {
            let big_prize = daily_prize_pool * 60 / 100;
            let small_prize = daily_prize_pool * 10 / 100;
            let prize_splits = vec![big_prize, small_prize, small_prize, small_prize, small_prize];

            let mut local_seed = cfg.rng_seed;
            for (idx, prize) in prize_splits.into_iter().enumerate() {
                if let Some(winner) = pick_weighted_winner(&user_entries, total_tickets, local_seed, idx as u64) {
                    winners.push(WinnerPayout {
                        winner,
                        amount: prize as u64,
                    });
                    local_seed = local_seed.wrapping_add(prize as u64).wrapping_add(idx as u64);
                }
            }

            // Update rng seed for next draw based on results and recent slot.
            cfg.rng_seed = derive_seed(cfg.rng_seed, clock.slot, &winners);
        } else {
            cfg.rng_seed = derive_seed(cfg.rng_seed, clock.slot, &[]);
        }

        // Jackpot logic
        cfg.days_since_last_jackpot = cfg
            .days_since_last_jackpot
            .checked_add(1)
            .ok_or(ErrorCode::MathOverflow)?;

        let jackpot_chance = calculate_jackpot_chance(
            cfg.base_jackpot_chance_bps,
            cfg.max_jackpot_chance_bps,
            cfg.days_since_last_jackpot,
        );
        let roll = pseudo_random(cfg.rng_seed, clock.slot, draw_state.draw_index) % 10_000;

        let mut jackpot_event: Option<JackpotResult> = None;
        if roll < jackpot_chance as u64 && cfg.jackpot_pool_lamports > 0 && total_tickets > 0 {
            let payout = (cfg.jackpot_pool_lamports as u128)
                .checked_mul((10_000u128 - cfg.jackpot_carryover_bps as u128))
                .ok_or(ErrorCode::MathOverflow)? / 10_000u128;
            let carryover = cfg
                .jackpot_pool_lamports
                .checked_sub(payout as u64)
                .ok_or(ErrorCode::MathOverflow)?;
            let jackpot_winner =
                pick_weighted_winner(&user_entries, total_tickets, cfg.rng_seed, draw_state.draw_index).unwrap();

            cfg.jackpot_pool_lamports = carryover;
            cfg.cumulative_jackpot_payouts = cfg
                .cumulative_jackpot_payouts
                .checked_add(payout as u64)
                .ok_or(ErrorCode::MathOverflow)?;
            cfg.days_since_last_jackpot = 0;

            jackpot_event = Some(JackpotResult {
                winner: jackpot_winner,
                payout: payout as u64,
                carryover,
            });
        }

        draw_state.draw_index = draw_state
            .draw_index
            .checked_add(1)
            .ok_or(ErrorCode::MathOverflow)?;
        draw_state.last_draw_timestamp = clock.unix_timestamp;
        draw_state.total_active_users = user_entries.len() as u32;

        emit!(DailyDrawEvent {
            draw_index: draw_state.draw_index,
            timestamp: clock.unix_timestamp,
            daily_prize_pool: daily_prize_pool as u64,
            jackpot_increment: jackpot_increment as u64,
            house_fee: house_fee as u64,
            total_tickets,
            winners,
            jackpot: jackpot_event,
        });

        Ok(())
    }
}

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(
        init,
        payer = admin,
        space = 8 + GlobalConfig::LEN,
        seeds = [b"global-config"],
        bump
    )]
    pub global_config: Account<'info, GlobalConfig>,
    #[account(
        init,
        payer = admin,
        space = 8 + Vault::LEN,
        seeds = [b"vault", global_config.key().as_ref()],
        bump
    )]
    pub vault: Account<'info, Vault>,
    #[account(
        init,
        payer = admin,
        space = 8 + DailyDrawState::LEN,
        seeds = [b"daily-draw-state"],
        bump
    )]
    pub daily_draw_state: Account<'info, DailyDrawState>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct StakeSol<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(mut, seeds = [b"global-config"], bump = global_config.bump)]
    pub global_config: Account<'info, GlobalConfig>,
    #[account(mut, seeds = [b"vault", global_config.key().as_ref()], bump = vault.bump)]
    pub vault: Account<'info, Vault>,
    #[account(
        init_if_needed,
        payer = user,
        space = 8 + UserStake::LEN,
        seeds = [b"user-stake", user.key().as_ref()],
        bump
    )]
    pub user_stake: Account<'info, UserStake>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct UnstakeSol<'info> {
    #[account(mut)]
    pub user: Signer<'info>,
    #[account(mut, seeds = [b"global-config"], bump = global_config.bump)]
    pub global_config: Account<'info, GlobalConfig>,
    #[account(mut, seeds = [b"vault", global_config.key().as_ref()], bump = vault.bump)]
    pub vault: Account<'info, Vault>,
    #[account(
        mut,
        seeds = [b"user-stake", user.key().as_ref()],
        bump = user_stake.bump,
        has_one = user
    )]
    pub user_stake: Account<'info, UserStake>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct RunDailyDraw<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [b"global-config"], bump = global_config.bump)]
    pub global_config: Account<'info, GlobalConfig>,
    #[account(mut, seeds = [b"vault", global_config.key().as_ref()], bump = vault.bump)]
    pub vault: Account<'info, Vault>,
    #[account(mut, seeds = [b"daily-draw-state"], bump = daily_draw_state.bump)]
    pub daily_draw_state: Account<'info, DailyDrawState>,
}

#[account]
pub struct GlobalConfig {
    pub bump: u8,
    pub admin: Pubkey,
    pub apy_bps: u16,
    pub fee_bps: u16,
    pub daily_prize_bps: u16,
    pub jackpot_bps: u16,
    pub min_lock_seconds: i64,
    pub early_unstake_penalty_bps: u16,
    pub last_yield_timestamp: i64,
    pub jackpot_pool_lamports: u64,
    pub house_fee_lamports: u64,
    pub cumulative_prize_lamports: u64,
    pub cumulative_jackpot_payouts: u64,
    pub days_since_last_jackpot: u32,
    pub base_jackpot_chance_bps: u16,
    pub max_jackpot_chance_bps: u16,
    pub jackpot_carryover_bps: u16,
    pub rng_seed: u64,
}

impl GlobalConfig {
    pub const LEN: usize = 1 // bump
        + 32 // admin
        + 16 // u16 fields (8 of them)
        + 16 // i64 fields (2 of them)
        + 40 // u64 fields (5 of them)
        + 4; // u32 field
}

#[account]
pub struct Vault {
    pub bump: u8,
    pub vault_authority: Pubkey,
    pub total_staked_lamports: u64,
}

impl Vault {
    pub const LEN: usize = 1 + 32 + 8;
}

#[account]
pub struct UserStake {
    pub bump: u8,
    pub user: Pubkey,
    pub staked_lamports: u64,
    pub last_stake_ts: i64,
    pub last_unstake_ts: i64,
    pub bonus_multiplier_bps: u16,
    pub has_received_bonus: bool,
    pub tickets_cached: u64,
}

impl UserStake {
    pub const LEN: usize = 1 + 32 + 8 + 8 + 8 + 2 + 1 + 8;
}

#[account]
pub struct DailyDrawState {
    pub bump: u8,
    pub last_draw_timestamp: i64,
    pub draw_index: u64,
    pub total_active_users: u32,
}

impl DailyDrawState {
    pub const LEN: usize = 1 + 8 + 8 + 4;
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct InitConfigParams {
    pub apy_bps: u16,
    pub fee_bps: u16,
    pub daily_prize_bps: u16,
    pub jackpot_bps: u16,
    pub min_lock_seconds: i64,
    pub early_unstake_penalty_bps: u16,
    pub base_jackpot_chance_bps: u16,
    pub max_jackpot_chance_bps: u16,
    pub jackpot_carryover_bps: u16,
    pub initial_rng_seed: Option<u64>,
}

#[event]
pub struct StakeEvent {
    pub user: Pubkey,
    pub amount: u64,
    pub bonus_multiplier_bps: u16,
    pub new_stake: u64,
    pub tickets: u64,
}

#[event]
pub struct UnstakeEvent {
    pub user: Pubkey,
    pub requested_amount: u64,
    pub penalty: u64,
    pub returned_amount: u64,
    pub remaining_stake: u64,
    pub tickets: u64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct WinnerPayout {
    pub winner: Pubkey,
    pub amount: u64,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone)]
pub struct JackpotResult {
    pub winner: Pubkey,
    pub payout: u64,
    pub carryover: u64,
}

#[event]
pub struct DailyDrawEvent {
    pub draw_index: u64,
    pub timestamp: i64,
    pub daily_prize_pool: u64,
    pub jackpot_increment: u64,
    pub house_fee: u64,
    pub total_tickets: u64,
    pub winners: Vec<WinnerPayout>,
    pub jackpot: Option<JackpotResult>,
}

fn calculate_tickets(staked_lamports: u64, bonus_multiplier_bps: u16) -> u64 {
    if staked_lamports < TICKET_SCALE_LAMPORTS {
        return 0;
    }
    let normalized = staked_lamports / TICKET_SCALE_LAMPORTS;
    let base = integer_sqrt(normalized as u128);
    let boosted = base
        .checked_mul(bonus_multiplier_bps as u128)
        .unwrap_or_default()
        / 10_000u128;
    boosted as u64
}

fn integer_sqrt(value: u128) -> u128 {
    // Newton's method for integer square root.
    if value == 0 {
        return 0;
    }
    let mut x0 = value / 2 + 1;
    let mut x1 = (x0 + value / x0) / 2;
    while x1 < x0 {
        x0 = x1;
        x1 = (x0 + value / x0) / 2;
    }
    x0
}

fn draw_bonus_multiplier(cfg: &Account<GlobalConfig>, stake: &Account<UserStake>, slot: u64) -> Result<u16> {
    let roll = (pseudo_random(cfg.rng_seed, slot, stake.bonus_multiplier_bps as u64) % 10_000) as u16;
    let multiplier = match roll {
        0..=5499 => random_range(slot, 12_000, 20_000),  // ~55% chance, 1.2x-2.0x
        5500..=8499 => random_range(slot + 1, 20_000, 30_000), // ~30%
        8500..=9499 => random_range(slot + 2, 30_000, 50_000), // ~10%
        9500..=9899 => random_range(slot + 3, 50_000, 70_000), // ~4%
        _ => random_range(slot + 4, 70_000, 100_000),          // ~1%
    };
    Ok(multiplier as u16)
}

fn random_range(seed: u64, min: u64, max: u64) -> u64 {
    let span = max - min;
    let roll = pseudo_random(seed, min, max) % span;
    min + roll
}

fn compute_virtual_yield(total_staked: u64, apy_bps: u16, elapsed_seconds: u64) -> u64 {
    if total_staked == 0 || elapsed_seconds == 0 {
        return 0;
    }
    let yearly = (total_staked as u128)
        .checked_mul(apy_bps as u128)
        .unwrap_or_default()
        / 10_000u128;
    let accrued = yearly
        .checked_mul(elapsed_seconds as u128)
        .unwrap_or_default()
        / SECONDS_PER_YEAR as u128;
    accrued as u64
}

fn pseudo_random(seed: u64, slot: u64, salt: u64) -> u64 {
    let hash = hashv(&[
        &seed.to_le_bytes(),
        &slot.to_le_bytes(),
        &salt.to_le_bytes(),
    ]);
    u64::from_le_bytes(hash.to_bytes()[..8].try_into().unwrap())
}

fn pick_weighted_winner(entries: &[(Pubkey, u64)], total_tickets: u64, seed: u64, salt: u64) -> Option<Pubkey> {
    if total_tickets == 0 {
        return None;
    }
    let roll = pseudo_random(seed, salt, total_tickets) % total_tickets;
    let mut cursor = 0u64;
    for (key, tickets) in entries.iter() {
        cursor = cursor.checked_add(*tickets).ok()?;
        if roll < cursor {
            return Some(*key);
        }
    }
    None
}

fn calculate_jackpot_chance(base: u16, max: u16, days: u32) -> u16 {
    let incremental = (JACKPOT_GROWTH_BPS_PER_DAY as u32)
        .checked_mul(days)
        .unwrap_or(0);
    let chance = base as u32 + incremental;
    std::cmp::min(chance as u16, max)
}

fn derive_seed(current_seed: u64, slot: u64, winners: &[WinnerPayout]) -> u64 {
    let mut data = vec![];
    data.extend_from_slice(&current_seed.to_le_bytes());
    data.extend_from_slice(&slot.to_le_bytes());
    for w in winners {
        data.extend_from_slice(&w.winner.to_bytes());
        data.extend_from_slice(&w.amount.to_le_bytes());
    }
    let hash = hashv(&[&data]);
    u64::from_le_bytes(hash.to_bytes()[..8].try_into().unwrap())
}

#[error_code]
pub enum ErrorCode {
    #[msg("Unauthorized")]
    Unauthorized,
    #[msg("Invalid amount")]
    InvalidAmount,
    #[msg("Insufficient staked balance")]
    InsufficientStake,
    #[msg("Math overflow")]
    MathOverflow,
    #[msg("Invalid elapsed time")]
    InvalidElapsedTime,
    #[msg("Bump not found")]
    BumpNotFound,
}
