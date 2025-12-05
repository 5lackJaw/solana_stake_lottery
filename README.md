# SOL Stake Lottery (Phase 1)

Stake SOL, roll a one-time bonus multiplier, and take daily shots at prizes and jackpots. Principal stays intact unless you exit early and pay the configured penalty. Yield is simulated in-program for now and split into daily prizes, a rolling jackpot, and a small house fee.

## Mechanics
- Stake SOL into a program-owned vault (Anchor program `lotto_vault`).
- First stake rolls a weighted bonus multiplier (1.2x–10x) that boosts tickets forever.
- Tickets scale with the square root of stake (diminishing returns) and the stored bonus.
- Early unstake before `min_lock_seconds` pays a penalty into the jackpot pool.
- Daily draw (admin-triggered in Phase 1) accrues virtual yield, splits it 70/25/5 (prize/jackpot/house), selects 1 big + 4 small winners, and can trigger a jackpot win with a growing chance.

## Repo Layout
- `apps/web` — Next.js 14 (App Router) + Tailwind front-end with wallet adapter, staking/unstaking flows, admin draw button.
- `programs/lotto_vault` — Anchor smart contract.
- `tests/lotto_vault.ts` — Anchor integration test flow (init → stake → draw).
- `scripts/admin` — Node/TypeScript helper to run the daily draw from CLI.

## Getting Started
1) Install deps
```bash
npm install
npm install --workspace apps/web --legacy-peer-deps
```

2) Start local validator + deploy program
```bash
solana-test-validator --reset
anchor build
anchor deploy
```

3) Run Anchor tests
```bash
npm run test:anchor
```

4) Run web app (talks to `NEXT_PUBLIC_SOLANA_RPC` or localnet by default)
```bash
npm run dev:web
```

5) Admin draw via script (uses local wallet `~/.config/solana/id.json`)
```bash
cd scripts
npm install
npm run run:draw
```

## Environment
- `NEXT_PUBLIC_SOLANA_RPC` — RPC endpoint (default `http://127.0.0.1:8899`).
- `NEXT_PUBLIC_PROGRAM_ID` — Program ID if different from repo default.
- `NEXT_PUBLIC_ADMIN_PUBKEY` — Public key allowed to trigger `run_daily_draw` in UI.

## Next Steps / TODO
- Integrate VRF or on-chain randomness for draws.
- Permissionless/keeper-driven daily draws.
- On-chain prize/jackpot claim account and UI.
- Streaks, referrals, and paid boosts.
- Swap virtual yield with a real staking/yield integration.
