use futures_util::{
    StreamExt,
    future::{BoxFuture, join_all},
    stream::BoxStream,
};
use solana_client::{
    nonblocking::{pubsub_client::PubsubClient, rpc_client::RpcClient},
    rpc_config::{RpcSendTransactionConfig, RpcSignatureSubscribeConfig},
    rpc_response::{Response, RpcSignatureResult},
};
use solana_commitment_config::CommitmentConfig;
use solana_sdk::{
    instruction::Instruction,
    pubkey::Pubkey,
    signature::Signature,
    signer::{Signer, keypair::Keypair},
    transaction::Transaction,
};
use spl_associated_token_account_interface::{
    address::get_associated_token_address, instruction::create_associated_token_account_idempotent,
};
use spl_token_interface::instruction::{close_account, sync_native};
use std::{
    io::IsTerminal,
    time::{Duration, Instant},
};
use tokio::time::{interval_at, sleep};

use super::{RpcArgs, SignerArgs};

const RESEND_INTERVAL: Duration = Duration::from_secs(2);
const TIMEOUT: Duration = Duration::from_secs(90);

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    rpc: RpcArgs,
    #[command(flatten)]
    signer: SignerArgs,
    /// Amount of SOL to wrap, in lamports
    #[arg(long, default_value_t = 5_000_000)]
    amount: u64,
    /// Skip the RPC node's preflight simulation, which otherwise counts towards the timings
    #[arg(long)]
    skip_preflight: bool,
    /// Solana websocket endpoint, e.g. wss://api.mainnet-beta.solana.com. Commitment levels are
    /// timed from signatureSubscribe notifications
    #[arg(long, env = "WS_URL")]
    ws_url: url::Url,
}

/// Elapsed times since the transaction was sent, measured when each level was first observed.
struct Timings {
    signature: Signature,
    processed: Duration,
    confirmed: Duration,
    finalized: Duration,
}

impl Args {
    pub async fn run(self) -> anyhow::Result<()> {
        let signer_wallet: &Keypair = &self.signer.keypair;
        let client = self.rpc.client();
        let pubkey = signer_wallet.pubkey();
        let native_mint = spl_token_interface::native_mint::ID;
        let wsol_account = get_associated_token_address(&pubkey, &native_mint);

        let wrap_ixs = [
            create_associated_token_account_idempotent(
                &pubkey,
                &pubkey,
                &native_mint,
                &spl_token_interface::ID,
            ),
            solana_system_interface::instruction::transfer(&pubkey, &wsol_account, self.amount),
            sync_native(&spl_token_interface::ID, &wsol_account)?,
        ];
        // Closing a WSOL account sends its lamports (the balance plus rent) back to the owner.
        let unwrap_ixs = [close_account(
            &spl_token_interface::ID,
            &wsol_account,
            &pubkey,
            &pubkey,
            &[],
        )?];

        let config = RpcSendTransactionConfig {
            skip_preflight: self.skip_preflight,
            ..Default::default()
        };
        let ws = PubsubClient::new(self.ws_url.as_str()).await?;

        // Only the host is printed, as provider URLs often embed an API key.
        header(self.ws_url.host_str().unwrap_or("unknown"));

        let mut total = Duration::ZERO;
        let existing = wsol_balance(&client, &wsol_account).await?;
        if existing >= self.amount {
            println!("wrap    skipped, WSOL balance is already {existing} lamports");
        } else {
            let wrap = bench_transaction(
                &client,
                &ws,
                signer_wallet,
                &wrap_ixs,
                config,
            )
            .await?;
            println!("{}", describe("wrap", &wrap));
            total += wrap.finalized;
        }
        let unwrap = bench_transaction(
            &client,
            &ws,
            signer_wallet,
            &unwrap_ixs,
            config,
        )
        .await?;
        println!("{}", describe("unwrap", &unwrap));
        total += unwrap.finalized;

        // Right-aligned under the finalized column.
        println!("{:<47}{:>10}", "total", ms(total));
        Ok(())
    }
}

/// The WSOL balance in lamports, or 0 if the associated token account doesn't exist.
async fn wsol_balance(client: &RpcClient, wsol_account: &Pubkey) -> anyhow::Result<u64> {
    if client
        .get_account_with_commitment(wsol_account, client.commitment())
        .await?
        .value
        .is_none()
    {
        return Ok(0);
    }
    Ok(client
        .get_token_account_balance(wsol_account)
        .await?
        .amount
        .parse()?)
}

/// Dims secondary text, unless stdout isn't a terminal or NO_COLOR is set.
fn dim(text: String) -> String {
    if std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[2m{text}\x1b[0m")
    } else {
        text
    }
}

fn header(host: &str) {
    println!("{host}");
    println!(
        "{}",
        dim(format!(
            "{:<7} {:<13}  {:>10}  {:>10}  {:>10}",
            "", "signature", "processed", "confirmed", "finalized"
        ))
    );
}

/// One table row per transaction, columns aligned with `header`.
fn describe(label: &str, t: &Timings) -> String {
    let sig = t.signature.to_string();
    format!(
        "{label:<7} {}  {:>10}  {:>10}  {:>10}",
        dim(format!("{}…{}", &sig[..8], &sig[sig.len() - 4..])),
        ms(t.processed),
        ms(t.confirmed),
        ms(t.finalized)
    )
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

/// What's needed to follow a sent transaction until it is finalized.
struct Sent<'a> {
    client: &'a RpcClient,
    transaction: &'a Transaction,
    config: RpcSendTransactionConfig,
    signature: Signature,
    start: Instant,
    last_valid_block_height: u64,
}

impl Sent<'_> {
    /// Re-broadcasts the transaction, as the RPC node may have dropped it, and fails once its
    /// blockhash has expired without it landing.
    async fn rebroadcast(&self) -> anyhow::Result<()> {
        self.client
            .send_transaction_with_config(self.transaction, self.config)
            .await?;
        if self.client.get_block_height().await? > self.last_valid_block_height {
            anyhow::bail!("Transaction was never included and its blockhash expired (dropped)");
        }
        Ok(())
    }

    fn timings(&self, times: [Duration; 3]) -> Timings {
        Timings {
            signature: self.signature,
            processed: times[0],
            confirmed: times[1],
            finalized: times[2],
        }
    }
}

type Unsubscribe = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;
type SignatureStream<'a> = BoxStream<'a, Response<RpcSignatureResult>>;

/// One `signatureSubscribe` stream per commitment level.
struct Subscriptions<'a> {
    processed: SignatureStream<'a>,
    confirmed: SignatureStream<'a>,
    finalized: SignatureStream<'a>,
    unsubscribe: Vec<Unsubscribe>,
}

async fn subscribe<'a>(
    ws: &'a PubsubClient,
    signature: &Signature,
) -> anyhow::Result<Subscriptions<'a>> {
    let mut unsubscribe = vec![];
    let mut streams = vec![];
    for commitment in [
        CommitmentConfig::processed(),
        CommitmentConfig::confirmed(),
        CommitmentConfig::finalized(),
    ] {
        let (stream, unsub) = ws
            .signature_subscribe(
                signature,
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(commitment),
                    enable_received_notification: Some(false),
                }),
            )
            .await?;
        streams.push(stream);
        unsubscribe.push(unsub);
    }
    let mut streams = streams.into_iter();
    Ok(Subscriptions {
        processed: streams.next().unwrap(),
        confirmed: streams.next().unwrap(),
        finalized: streams.next().unwrap(),
        unsubscribe,
    })
}

/// Sends a transaction and returns how long it took to reach each commitment level.
async fn bench_transaction(
    client: &RpcClient,
    ws: &PubsubClient,
    signer: &Keypair,
    instructions: &[Instruction],
    config: RpcSendTransactionConfig,
) -> anyhow::Result<Timings> {
    let (recent_blockhash, last_valid_block_height) = client
        .get_latest_blockhash_with_commitment(client.commitment())
        .await?;
    let transaction = Transaction::new_signed_with_payer(
        instructions,
        Some(&signer.pubkey()),
        &[signer],
        recent_blockhash,
    );
    let signature = transaction.signatures[0];

    // Subscribing before sending means no notification can be missed, and the setup isn't timed.
    let subscriptions = subscribe(ws, &signature).await?;

    // The timer starts right before sending, so it includes any preflight simulation.
    let start = Instant::now();
    client
        .send_transaction_with_config(&transaction, config)
        .await?;

    let sent = Sent {
        client,
        transaction: &transaction,
        config,
        signature,
        start,
        last_valid_block_height,
    };
    wait_ws(&sent, subscriptions).await
}

async fn wait_ws(sent: &Sent<'_>, subs: Subscriptions<'_>) -> anyhow::Result<Timings> {
    let Subscriptions {
        mut processed,
        mut confirmed,
        mut finalized,
        unsubscribe,
    } = subs;

    let mut times: [Option<Duration>; 3] = [None; 3];
    let deadline = sleep(TIMEOUT.saturating_sub(sent.start.elapsed()));
    tokio::pin!(deadline);
    let mut resend = interval_at(
        tokio::time::Instant::now() + RESEND_INTERVAL,
        RESEND_INTERVAL,
    );

    while times[2].is_none() {
        let (level, update) = tokio::select! {
            Some(update) = processed.next(), if times[0].is_none() => (0, update),
            Some(update) = confirmed.next(), if times[1].is_none() => (1, update),
            Some(update) = finalized.next() => (2, update),
            _ = resend.tick() => {
                if times[0].is_none() {
                    sent.rebroadcast().await?;
                }
                continue;
            }
            _ = &mut deadline => {
                anyhow::bail!("Timed out waiting for finalization after {TIMEOUT:?}");
            }
        };
        let elapsed = sent.start.elapsed();

        if let RpcSignatureResult::ProcessedSignature(result) = update.value
            && let Some(err) = result.err
        {
            anyhow::bail!("Transaction failed: {err}");
        }
        // A higher level implies the lower ones, whose notifications may arrive later.
        for time in &mut times[..=level] {
            time.get_or_insert(elapsed);
        }
    }

    join_all(unsubscribe.into_iter().map(|unsub| unsub())).await;

    Ok(sent.timings(times.map(Option::unwrap)))
}
