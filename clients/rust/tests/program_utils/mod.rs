//! Test harness for the Bubblegum V1 instruction tests that used to live in
//! `programs/bubblegum/program/tests`. Those tests linked the program crate
//! (Anchor 0.29 / solana-program 1.18) and ran on solana-program-test 1.18,
//! which cannot load an SBPF v3 build. This port builds the same
//! instructions with the generated client instead, so it runs on the client's
//! solana-program-test.
#![allow(dead_code)]

pub mod context;
pub mod digital_asset;
pub mod tree;

use mpl_bubblegum::{
    errors::MplBubblegumError,
    hash::{hash_creators, hash_metadata},
    types::MetadataArgs,
};
use solana_program::{pubkey, pubkey::Pubkey};
use solana_program_test::{BanksClientError, ProgramTest, ProgramTestContext};
use solana_sdk::{
    instruction::InstructionError,
    signature::{Keypair, SignerError},
    signer::Signer,
    transaction::{Transaction, TransactionError},
};
use solana_system_interface::instruction as system_instruction;

/// SPL Account Compression, used by the V1 instructions.
pub const SPL_ACCOUNT_COMPRESSION_ID: Pubkey =
    pubkey!("cmtDvXumGCrqC1Age74AVPhSRVXJMd8PJS91L8KbNCK");

/// SPL Noop, used by the V1 instructions.
pub const SPL_NOOP_ID: Pubkey = pubkey!("noopb9bkMVfRPU8AsbpTUg8AQkHtKwMYZiFUjNRtMmV");

/// The Bubblegum PDA that is the collection authority on Token Metadata CPIs.
pub const BUBBLEGUM_SIGNER: Pubkey = pubkey!("4ewWZC5gT6TGpm5LZNDs9wVonfUT2q5PP5sc9kVbwMAK");

#[derive(Debug)]
pub enum Error {
    AccountNotFound(Pubkey),
    // Borsh (de)serialization or hashing of client types.
    Io(std::io::Error),
    BanksClient(BanksClientError),
    BytemuckPod(bytemuck::PodCastError),
    // The on-chain (via banks) and locally computed roots for a tree do not match.
    RootMismatch,
    Signer(SignerError),
}

pub type Result<T> = std::result::Result<T, Box<Error>>;
pub type BanksResult<T> = std::result::Result<T, BanksClientError>;

/// Program test with Bubblegum plus the programs the V1 instructions call:
/// SPL Account Compression, SPL Noop and Token Metadata (binaries from
/// `programs/.bin`; SPL Token and Associated Token are built into
/// solana-program-test).
pub fn program_test() -> ProgramTest {
    let mut test = ProgramTest::new("bubblegum", mpl_bubblegum::ID, None);
    test.add_program("spl_noop", SPL_NOOP_ID, None);
    test.add_program("spl_account_compression", SPL_ACCOUNT_COMPRESSION_ID, None);
    test.add_program("mpl_token_metadata", mpl_token_metadata::ID, None);
    test.set_compute_max_units(1_400_000);
    test
}

// Helper method to copy keypairs for testing, since they don't implement
// `Copy/Clone` themselves (for some good reasons).
pub fn clone_keypair(k: &Keypair) -> Keypair {
    k.insecure_clone()
}

// Computes the `data_hash` and `creator_hash` with the client's hashing
// helpers (the same values the program computes on-chain).
pub fn compute_metadata_hashes(metadata_args: &MetadataArgs) -> Result<([u8; 32], [u8; 32])> {
    let data_hash = hash_metadata(metadata_args).map_err(Error::Io)?;
    let creator_hash = hash_creators(metadata_args.creators.as_slice());
    Ok((data_hash, creator_hash))
}

#[derive(Debug)]
pub struct LeafArgs {
    pub owner: Keypair,
    pub delegate: Keypair,
    pub metadata: MetadataArgs,
    pub nonce: u64,
    pub index: u32,
}

impl Clone for LeafArgs {
    fn clone(&self) -> Self {
        LeafArgs {
            owner: clone_keypair(&self.owner),
            delegate: clone_keypair(&self.delegate),
            metadata: self.metadata.clone(),
            nonce: self.nonce,
            index: self.index,
        }
    }
}

impl LeafArgs {
    // Creates a new object with some default values.
    pub fn new(owner: &Keypair, metadata: MetadataArgs) -> Self {
        LeafArgs {
            owner: clone_keypair(owner),
            delegate: clone_keypair(owner),
            metadata,
            nonce: 0,
            index: 0,
        }
    }
}

/// Transfers `lamports` from the context payer to `to`.
pub async fn airdrop(
    context: &mut ProgramTestContext,
    to: &Pubkey,
    lamports: u64,
) -> BanksResult<()> {
    let tx = Transaction::new_signed_with_payer(
        &[system_instruction::transfer(
            &context.payer.pubkey(),
            to,
            lamports,
        )],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );

    context.banks_client.process_transaction(tx).await
}

/// Pads the string to the desired size with `0u8`s.
/// NOTE: it is assumed that the string's size is never larger than the given size.
pub fn puffed_out_string(s: &str, size: usize) -> String {
    let padding = vec![0u8; size - s.len()];
    s.to_string() + &String::from_utf8(padding).unwrap()
}

/// Asserts that `result` failed in instruction 0 with the given Bubblegum error.
pub fn assert_bubblegum_error<T>(result: Result<T>, expected: MplBubblegumError) {
    match result {
        Err(err) => match *err {
            Error::BanksClient(BanksClientError::TransactionError(e)) => match e {
                TransactionError::InstructionError(0, InstructionError::Custom(code)) => {
                    assert_eq!(MplBubblegumError::try_from(code), Ok(expected));
                }
                other => panic!("Wrong transaction error: {:?}", other),
            },
            other => panic!("Wrong variant: {:?}", other),
        },
        Ok(_) => panic!("Should have failed"),
    }
}
