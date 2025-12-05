import * as anchor from "@coral-xyz/anchor";
import { PublicKey } from "@solana/web3.js";
import idl from "../../apps/web/lib/idl/lotto_vault.json";

const PROGRAM_ID = new PublicKey(
  process.env.PROGRAM_ID ?? (idl as any).address
);

async function main() {
  const provider = anchor.AnchorProvider.local();
  anchor.setProvider(provider);

  const program = new anchor.Program(idl as anchor.Idl, PROGRAM_ID, provider);
  const [globalConfig] = PublicKey.findProgramAddressSync(
    [Buffer.from("global-config")],
    PROGRAM_ID
  );
  const [vault] = PublicKey.findProgramAddressSync(
    [Buffer.from("vault"), globalConfig.toBuffer()],
    PROGRAM_ID
  );
  const [drawState] = PublicKey.findProgramAddressSync(
    [Buffer.from("daily-draw-state")],
    PROGRAM_ID
  );

  const allUserStakes = await program.account.userStake.all();
  console.log(`Running draw with ${allUserStakes.length} user stake accounts`);

  const sig = await program.methods
    .runDailyDraw()
    .accounts({
      admin: provider.wallet.publicKey,
      globalConfig,
      vault,
      dailyDrawState: drawState,
    })
    .remainingAccounts(
      allUserStakes.map((u) => ({
        pubkey: u.publicKey,
        isSigner: false,
        isWritable: false,
      }))
    )
    .rpc();

  console.log("Draw executed:", sig);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
