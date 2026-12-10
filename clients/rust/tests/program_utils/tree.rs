use super::{
    clone_keypair, compute_metadata_hashes, Error, LeafArgs, Result, BUBBLEGUM_SIGNER,
    SPL_ACCOUNT_COMPRESSION_ID, SPL_NOOP_ID,
};
use mpl_account_compression::{state::CONCURRENT_MERKLE_TREE_HEADER_SIZE_V1, ConcurrentMerkleTree};
use mpl_bubblegum::{
    accounts::{TreeConfig, Voucher},
    instructions::{
        BurnBuilder, CancelRedeemBuilder, CreateTreeConfigBuilder, DecompressV1Builder,
        DelegateBuilder, MintToCollectionV1Builder, MintV1Builder, RedeemBuilder,
        SetDecompressibleStateBuilder, SetTreeDelegateBuilder, TransferBuilder,
        UnverifyCreatorBuilder, VerifyCollectionBuilder, VerifyCreatorBuilder,
    },
    types::{DecompressibleState, LeafSchema},
    utils::get_asset_id,
};
use mpl_token_metadata::accounts::{MasterEdition, Metadata};
use solana_program::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
};
use solana_program_test::BanksClient;
use solana_sdk::{
    account::Account,
    signature::{Keypair, Signer},
    signer::signers::Signers,
    transaction::Transaction,
};
use solana_system_interface::instruction as system_instruction;
use spl_associated_token_account::get_associated_token_address;
use spl_merkle_tree_reference::{MerkleTree, Node};
use std::{convert::TryFrom, mem::size_of};

/// Seed prefix of the `Voucher` PDA (the program derives it from the nonce's
/// little-endian bytes).
pub const VOUCHER_PREFIX: &[u8] = b"voucher";

/// Mint authority PDA of a decompressed asset.
pub fn decompress_mint_auth_pda(mint_key: Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[mint_key.as_ref()], &mpl_bubblegum::ID).0
}

/// Mint PDA of a decompressed asset (same derivation as the asset id).
pub fn decompress_mint_pda(voucher: &Voucher) -> Pubkey {
    let nonce = match voucher.leaf_schema {
        LeafSchema::V1 { nonce, .. } | LeafSchema::V2 { nonce, .. } => nonce,
    };
    get_asset_id(&voucher.merkle_tree, nonce)
}

/// Anchor account discriminator: `sha256("account:<Name>")[..8]`.
pub fn account_discriminator(name: &str) -> [u8; 8] {
    let hash = solana_program::hash::hash(format!("account:{name}").as_bytes());
    hash.to_bytes()[..8].try_into().unwrap()
}

// A convenience object that records some of the parameters for compressed
// trees and generates TX builders with the default configuration for each
// operation.
pub struct Tree<const MAX_DEPTH: usize, const MAX_BUFFER_SIZE: usize> {
    pub tree_creator: Keypair,
    pub tree_delegate: Keypair,
    pub merkle_tree: Keypair,
    pub canopy_depth: u32,
    client: BanksClient,
    // The will be kept in sync with changes to the leaves.
    proof_tree: MerkleTree,
    // Keep track of how many mint TXs executed successfully such that we can automatically
    // populate the `nonce` and `index` of leaf args instead of having to do it manually.
    num_minted: u64,
}

/// What to update in the local copy of the tree (and the leaf arguments)
/// after a transaction succeeds.
pub enum OnSuccess<'a> {
    Nothing,
    Mint {
        args: &'a mut LeafArgs,
        collection_verified: bool,
    },
    ZeroLeaf(u32),
    UpdateLeaf(&'a LeafArgs),
    Transfer {
        args: &'a mut LeafArgs,
        new_owner: Keypair,
    },
    Delegate {
        args: &'a mut LeafArgs,
        new_delegate: Keypair,
    },
    SetTreeDelegate(Keypair),
    CreatorVerification {
        args: &'a mut LeafArgs,
        creator: Pubkey,
        verified: bool,
    },
    VerifyCollection(&'a mut LeafArgs),
}

// Helper object to execute and easily alter characteristics of transactions
// which contain a Bubblegum instruction. Executions don't consume the builder,
// which can be modified (payer, signers, extra accounts) before executing.
pub struct TxBuilder<'a, const MAX_DEPTH: usize, const MAX_BUFFER_SIZE: usize> {
    pub instruction: Instruction,
    pub additional_accounts: Vec<AccountMeta>,
    // The currently configured payer for the tx.
    pub payer: Pubkey,
    pub client: BanksClient,
    pub signers: Vec<Keypair>,
    pub tree: &'a mut Tree<MAX_DEPTH, MAX_BUFFER_SIZE>,
    // When some, indicates that a proof for the specified leaf index should
    // be computed from the inner tree and attached in the form of additional
    // accounts (but only if `self.additional_accounts.len() == 0`).
    pub need_proof: Option<u32>,
    pub on_success: OnSuccess<'a>,
}

impl<'a, const MAX_DEPTH: usize, const MAX_BUFFER_SIZE: usize>
    TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>
{
    pub async fn execute(&mut self) -> Result<()> {
        let recent_blockhash = self
            .client
            .get_latest_blockhash()
            .await
            .map_err(Error::BanksClient)?;

        let mut ix = self.instruction.clone();

        if self.additional_accounts.is_empty() {
            // We're only automatically adding the proof if there are no additional
            // accounts explicitly configured.
            if let Some(leaf_idx) = self.need_proof {
                ix.accounts
                    .append(&mut self.tree.proof_of_leaf_metas(leaf_idx))
            }
        } else {
            ix.accounts.extend(self.additional_accounts.iter().cloned());
        }

        let mut tx = Transaction::new_with_payer(&[ix], Some(&self.payer));

        // Using `try_partial_sign` to avoid panics (and get an error when something is
        // wrong instead) no matter what signers are configured.
        tx.try_partial_sign(&self.signers.iter().collect::<Vec<_>>(), recent_blockhash)
            .map_err(Error::Signer)?;

        self.client
            .process_transaction(tx)
            .await
            .map_err(Error::BanksClient)?;

        self.on_successful_execute()?;

        // Check the expected tree root matches on-chain state post tx.
        self.tree.check_expected_root().await
    }

    fn on_successful_execute(&mut self) -> Result<()> {
        match &mut self.on_success {
            OnSuccess::Nothing => Ok(()),
            OnSuccess::Mint {
                args,
                collection_verified,
            } => {
                // We're effectively using `num_minted` as the next index.
                args.index = u32::try_from(self.tree.num_minted()).unwrap();
                args.nonce = self.tree.num_minted();
                self.tree.inc_num_minted();
                if *collection_verified {
                    args.metadata.collection.as_mut().unwrap().verified = true;
                }
                self.tree.update_leaf(args)
            }
            OnSuccess::ZeroLeaf(index) => self.tree.zero_leaf(*index),
            OnSuccess::UpdateLeaf(args) => self.tree.update_leaf(args),
            OnSuccess::Transfer { args, new_owner } => {
                // After transfer, the new owner is also the new delegate.
                args.owner = clone_keypair(new_owner);
                args.delegate = clone_keypair(new_owner);
                self.tree.update_leaf(args)
            }
            OnSuccess::Delegate { args, new_delegate } => {
                args.delegate = clone_keypair(new_delegate);
                self.tree.update_leaf(args)
            }
            OnSuccess::SetTreeDelegate(new_delegate) => {
                self.tree.tree_delegate = clone_keypair(new_delegate);
                Ok(())
            }
            OnSuccess::CreatorVerification {
                args,
                creator,
                verified,
            } => {
                for c in args.metadata.creators.iter_mut() {
                    if c.address == *creator {
                        c.verified = *verified;
                        break;
                    }
                }
                self.tree.update_leaf(args)
            }
            OnSuccess::VerifyCollection(args) => {
                args.metadata.collection.as_mut().unwrap().verified = true;
                self.tree.update_leaf(args)
            }
        }
    }

    // Returning `&mut Self` to allow method chaining.
    pub fn set_signers(&mut self, signers: &[&Keypair]) -> &mut Self {
        self.signers = signers.iter().map(|k| clone_keypair(k)).collect();
        self
    }

    pub fn set_payer(&mut self, key: Pubkey) -> &mut Self {
        self.payer = key;
        self
    }

    pub fn set_additional_account_metas(&mut self, metas: &[AccountMeta]) -> &mut Self {
        self.additional_accounts = metas.to_vec();
        self
    }
}

impl<const MAX_DEPTH: usize, const MAX_BUFFER_SIZE: usize> Tree<MAX_DEPTH, MAX_BUFFER_SIZE> {
    pub fn with_creator_and_canopy(
        tree_creator: &Keypair,
        canopy: Option<u32>,
        client: BanksClient,
    ) -> Self {
        // Default proof tree construction.
        let proof_tree = MerkleTree::new(vec![Node::default(); 1 << MAX_DEPTH].as_slice());

        Tree {
            tree_creator: clone_keypair(tree_creator),
            tree_delegate: clone_keypair(tree_creator),
            merkle_tree: Keypair::new(),
            canopy_depth: canopy.unwrap_or(0),
            client,
            proof_tree,
            num_minted: 0,
        }
    }

    pub fn creator_pubkey(&self) -> Pubkey {
        self.tree_creator.pubkey()
    }

    pub fn tree_pubkey(&self) -> Pubkey {
        self.merkle_tree.pubkey()
    }

    pub fn authority(&self) -> Pubkey {
        TreeConfig::find_pda(&self.tree_pubkey()).0
    }

    pub fn voucher(&self, nonce: u64) -> Pubkey {
        Pubkey::find_program_address(
            &[
                VOUCHER_PREFIX,
                self.tree_pubkey().as_ref(),
                &nonce.to_le_bytes(),
            ],
            &mpl_bubblegum::ID,
        )
        .0
    }

    pub fn merkle_tree_account_size(&self) -> usize {
        let canopy_size = 32 * std::cmp::max((1 << (self.canopy_depth + 1)) - 2, 0);
        CONCURRENT_MERKLE_TREE_HEADER_SIZE_V1
            + size_of::<ConcurrentMerkleTree<MAX_DEPTH, MAX_BUFFER_SIZE>>()
            + canopy_size
    }

    // Helper method to execute a single-instruction transaction.
    pub async fn process_tx<T: Signers + ?Sized>(
        &mut self,
        instruction: Instruction,
        payer: &Pubkey,
        signing_keypairs: &T,
    ) -> Result<()> {
        let recent_blockhash = self
            .client
            .get_latest_blockhash()
            .await
            .map_err(Error::BanksClient)?;

        self.client
            .process_transaction(Transaction::new_signed_with_payer(
                &[instruction],
                Some(payer),
                signing_keypairs,
                recent_blockhash,
            ))
            .await
            .map_err(|err| Box::new(Error::BanksClient(err)))
    }

    // Allocates and pays for an account to hold the tree.
    pub async fn alloc(&mut self, payer: &Keypair) -> Result<()> {
        let rent = self.client.get_rent().await.map_err(Error::BanksClient)?;
        let account_size = self.merkle_tree_account_size();
        let lamports = rent.minimum_balance(account_size);

        let ix = system_instruction::create_account(
            &payer.pubkey(),
            &self.tree_pubkey(),
            lamports,
            u64::try_from(account_size).unwrap(),
            &SPL_ACCOUNT_COMPRESSION_ID,
        );

        let merkle_tree = clone_keypair(&self.merkle_tree);
        self.process_tx(ix, &payer.pubkey(), &[payer, &merkle_tree])
            .await
    }

    fn tx_builder<'a>(
        &'a mut self,
        instruction: Instruction,
        need_proof: Option<u32>,
        on_success: OnSuccess<'a>,
        payer: Pubkey,
        default_signers: &[&Keypair],
    ) -> TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE> {
        TxBuilder {
            instruction,
            additional_accounts: Vec::new(),
            payer,
            client: self.client.clone(),
            signers: default_signers.iter().map(|k| clone_keypair(k)).collect(),
            tree: self,
            need_proof,
            on_success,
        }
    }

    pub fn create_tree_tx(
        &mut self,
        payer: &Keypair,
        public: bool,
    ) -> TxBuilder<'_, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = CreateTreeConfigBuilder::new()
            .tree_config(self.authority())
            .merkle_tree(self.tree_pubkey())
            .payer(payer.pubkey())
            .tree_creator(self.creator_pubkey())
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .max_depth(u32::try_from(MAX_DEPTH).unwrap())
            .max_buffer_size(u32::try_from(MAX_BUFFER_SIZE).unwrap())
            .public(public)
            .instruction();

        self.tx_builder(ix, None, OnSuccess::Nothing, payer.pubkey(), &[payer])
    }

    pub async fn create(&mut self, payer: &Keypair) -> Result<()> {
        self.create_tree_tx(payer, false).execute().await
    }

    pub async fn create_public(&mut self, payer: &Keypair) -> Result<()> {
        self.create_tree_tx(payer, true).execute().await
    }

    fn mint_v1_ix(&self, tree_delegate: &Keypair, args: &LeafArgs) -> Instruction {
        MintV1Builder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .leaf_delegate(args.delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .payer(args.owner.pubkey())
            .tree_creator_or_delegate(tree_delegate.pubkey())
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .metadata(args.metadata.clone())
            .instruction()
    }

    // The tree delegate pays and signs; the leaf owner does not sign.
    pub fn mint_v1_non_owner_tx<'a>(
        &'a mut self,
        tree_delegate: &Keypair,
        args: &'a mut LeafArgs,
    ) -> TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = self.mint_v1_ix(tree_delegate, args);
        self.tx_builder(
            ix,
            None,
            OnSuccess::Mint {
                args,
                collection_verified: false,
            },
            tree_delegate.pubkey(),
            &[tree_delegate],
        )
    }

    pub fn mint_v1_tx<'a>(
        &'a mut self,
        tree_delegate: &Keypair,
        args: &'a mut LeafArgs,
    ) -> TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = self.mint_v1_ix(tree_delegate, args);
        let owner = clone_keypair(&args.owner);
        self.tx_builder(
            ix,
            None,
            OnSuccess::Mint {
                args,
                collection_verified: false,
            },
            owner.pubkey(),
            &[tree_delegate, &owner],
        )
    }

    // This assumes the owner is the account paying for the tx.
    pub async fn mint_v1(&mut self, tree_delegate: &Keypair, args: &mut LeafArgs) -> Result<()> {
        self.mint_v1_tx(tree_delegate, args).execute().await
    }

    pub async fn mint_v1_non_owner(
        &mut self,
        tree_delegate: &Keypair,
        args: &mut LeafArgs,
    ) -> Result<()> {
        self.mint_v1_non_owner_tx(tree_delegate, args)
            .execute()
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mint_to_collection_v1_tx<'a>(
        &'a mut self,
        tree_delegate: &Keypair,
        args: &'a mut LeafArgs,
        collection_authority: &Keypair,
        collection_mint: Pubkey,
        collection_metadata: Pubkey,
        edition_account: Pubkey,
        collection_record: Option<Pubkey>,
    ) -> TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = MintToCollectionV1Builder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .leaf_delegate(args.delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .payer(args.owner.pubkey())
            .tree_creator_or_delegate(tree_delegate.pubkey())
            .collection_authority(collection_authority.pubkey())
            .collection_authority_record_pda(collection_record)
            .collection_mint(collection_mint)
            .collection_metadata(collection_metadata)
            .collection_edition(edition_account)
            .bubblegum_signer(BUBBLEGUM_SIGNER)
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .token_metadata_program(mpl_token_metadata::ID)
            .metadata(args.metadata.clone())
            .instruction();

        let owner = clone_keypair(&args.owner);

        self.tx_builder(
            ix,
            None,
            OnSuccess::Mint {
                args,
                collection_verified: true,
            },
            owner.pubkey(),
            &[tree_delegate, &owner, collection_authority],
        )
    }

    pub async fn mint_to_collection_v1(
        &mut self,
        tree_delegate: &Keypair,
        args: &mut LeafArgs,
        collection_authority: &Keypair,
        collection_mint: Pubkey,
        collection_metadata: Pubkey,
        edition_account: Pubkey,
    ) -> Result<()> {
        self.mint_to_collection_v1_tx(
            tree_delegate,
            args,
            collection_authority,
            collection_mint,
            collection_metadata,
            edition_account,
            None,
        )
        .execute()
        .await
    }

    pub async fn decode_root(&mut self) -> Result<[u8; 32]> {
        let mut tree_account = self.read_account(self.tree_pubkey()).await?;

        let merkle_tree_bytes = tree_account.data.as_mut_slice();
        let (_header_bytes, rest) =
            merkle_tree_bytes.split_at_mut(CONCURRENT_MERKLE_TREE_HEADER_SIZE_V1);

        let merkle_tree_size = size_of::<ConcurrentMerkleTree<MAX_DEPTH, MAX_BUFFER_SIZE>>();
        let tree_bytes = &mut rest[..merkle_tree_size];

        let tree = bytemuck::try_from_bytes::<ConcurrentMerkleTree<MAX_DEPTH, MAX_BUFFER_SIZE>>(
            tree_bytes,
        )
        .map_err(Error::BytemuckPod)?;
        let root = tree.change_logs[tree.active_index as usize].root;

        Ok(root)
    }

    pub async fn burn_tx<'a>(
        &'a mut self,
        args: &'a LeafArgs,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        let ix = BurnBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey(), false)
            .leaf_delegate(args.delegate.pubkey(), false)
            .merkle_tree(self.tree_pubkey())
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .root(root)
            .data_hash(data_hash)
            .creator_hash(creator_hash)
            .nonce(args.nonce)
            .index(args.index)
            .instruction();

        Ok(self.tx_builder(
            ix,
            Some(args.index),
            OnSuccess::ZeroLeaf(args.index),
            args.owner.pubkey(),
            &[&args.owner],
        ))
    }

    pub async fn burn(&mut self, args: &LeafArgs) -> Result<()> {
        self.burn_tx(args).await?.execute().await
    }

    async fn creator_verification_tx<'a>(
        &'a mut self,
        args: &'a mut LeafArgs,
        creator: &Keypair,
        verify: bool,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        let ix = if verify {
            VerifyCreatorBuilder::new()
                .tree_config(self.authority())
                .leaf_owner(args.owner.pubkey())
                .leaf_delegate(args.delegate.pubkey())
                .merkle_tree(self.tree_pubkey())
                .payer(creator.pubkey())
                .creator(creator.pubkey())
                .log_wrapper(SPL_NOOP_ID)
                .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
                .root(root)
                .data_hash(data_hash)
                .creator_hash(creator_hash)
                .nonce(args.nonce)
                .index(args.index)
                .metadata(args.metadata.clone())
                .instruction()
        } else {
            UnverifyCreatorBuilder::new()
                .tree_config(self.authority())
                .leaf_owner(args.owner.pubkey())
                .leaf_delegate(args.delegate.pubkey())
                .merkle_tree(self.tree_pubkey())
                .payer(creator.pubkey())
                .creator(creator.pubkey())
                .log_wrapper(SPL_NOOP_ID)
                .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
                .root(root)
                .data_hash(data_hash)
                .creator_hash(creator_hash)
                .nonce(args.nonce)
                .index(args.index)
                .metadata(args.metadata.clone())
                .instruction()
        };

        let index = args.index;

        Ok(self.tx_builder(
            ix,
            Some(index),
            OnSuccess::CreatorVerification {
                args,
                creator: creator.pubkey(),
                verified: verify,
            },
            creator.pubkey(),
            &[creator],
        ))
    }

    pub async fn verify_creator(&mut self, args: &mut LeafArgs, creator: &Keypair) -> Result<()> {
        self.creator_verification_tx(args, creator, true)
            .await?
            .execute()
            .await
    }

    pub async fn unverify_creator(&mut self, args: &mut LeafArgs, creator: &Keypair) -> Result<()> {
        self.creator_verification_tx(args, creator, false)
            .await?
            .execute()
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn verify_collection_tx<'a>(
        &'a mut self,
        args: &'a mut LeafArgs,
        collection_authority: &Keypair,
        collection_mint: Pubkey,
        collection_metadata: Pubkey,
        edition_account: Pubkey,
        collection_record: Option<Pubkey>,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        let ix = VerifyCollectionBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .leaf_delegate(args.delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .payer(collection_authority.pubkey())
            .tree_creator_or_delegate(self.tree_creator.pubkey())
            .collection_authority(collection_authority.pubkey())
            .collection_authority_record_pda(collection_record)
            .collection_mint(collection_mint)
            .collection_metadata(collection_metadata)
            .collection_edition(edition_account)
            .bubblegum_signer(BUBBLEGUM_SIGNER)
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .token_metadata_program(mpl_token_metadata::ID)
            .root(root)
            .data_hash(data_hash)
            .creator_hash(creator_hash)
            .nonce(args.nonce)
            .index(args.index)
            .metadata(args.metadata.clone())
            .instruction();

        let index = args.index;

        Ok(self.tx_builder(
            ix,
            Some(index),
            OnSuccess::VerifyCollection(args),
            collection_authority.pubkey(),
            &[collection_authority],
        ))
    }

    pub async fn verify_collection(
        &mut self,
        args: &mut LeafArgs,
        collection_authority: &Keypair,
        collection_mint: Pubkey,
        collection_metadata: Pubkey,
        edition_account: Pubkey,
    ) -> Result<()> {
        self.verify_collection_tx(
            args,
            collection_authority,
            collection_mint,
            collection_metadata,
            edition_account,
            None,
        )
        .await?
        .execute()
        .await
    }

    pub async fn delegate_verify_collection(
        &mut self,
        args: &mut LeafArgs,
        collection_authority: &Keypair,
        collection_mint: Pubkey,
        collection_metadata: Pubkey,
        edition_account: Pubkey,
        collection_record: Pubkey,
    ) -> Result<()> {
        self.verify_collection_tx(
            args,
            collection_authority,
            collection_mint,
            collection_metadata,
            edition_account,
            Some(collection_record),
        )
        .await?
        .execute()
        .await
    }

    pub async fn transfer_tx<'a>(
        &'a mut self,
        args: &'a mut LeafArgs,
        new_leaf_owner: &Keypair,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        // Neither the owner nor the delegate is marked as a signer in the
        // instruction; whichever of them pays signs the transaction.
        let ix = TransferBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey(), false)
            .leaf_delegate(args.delegate.pubkey(), false)
            .new_leaf_owner(new_leaf_owner.pubkey())
            .merkle_tree(self.tree_pubkey())
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .root(root)
            .data_hash(data_hash)
            .creator_hash(creator_hash)
            .nonce(args.nonce)
            .index(args.index)
            .instruction();

        let owner = clone_keypair(&args.owner);
        let index = args.index;

        Ok(self.tx_builder(
            ix,
            Some(index),
            OnSuccess::Transfer {
                args,
                new_owner: clone_keypair(new_leaf_owner),
            },
            owner.pubkey(),
            &[&owner],
        ))
    }

    pub async fn transfer(&mut self, args: &mut LeafArgs, new_owner: &Keypair) -> Result<()> {
        self.transfer_tx(args, new_owner).await?.execute().await
    }

    pub async fn delegate_tx<'a>(
        &'a mut self,
        args: &'a mut LeafArgs,
        new_leaf_delegate: &Keypair,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        let ix = DelegateBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .previous_leaf_delegate(args.delegate.pubkey())
            .new_leaf_delegate(new_leaf_delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .root(root)
            .data_hash(data_hash)
            .creator_hash(creator_hash)
            .nonce(args.nonce)
            .index(args.index)
            .instruction();

        let owner = clone_keypair(&args.owner);
        let index = args.index;

        Ok(self.tx_builder(
            ix,
            Some(index),
            OnSuccess::Delegate {
                args,
                new_delegate: clone_keypair(new_leaf_delegate),
            },
            owner.pubkey(),
            &[&owner],
        ))
    }

    pub async fn delegate(&mut self, args: &mut LeafArgs, new_delegate: &Keypair) -> Result<()> {
        self.delegate_tx(args, new_delegate).await?.execute().await
    }

    pub async fn redeem_tx<'a>(
        &'a mut self,
        args: &'a LeafArgs,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;
        let (data_hash, creator_hash) = compute_metadata_hashes(&args.metadata)?;

        let ix = RedeemBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .leaf_delegate(args.delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .voucher(self.voucher(args.nonce))
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .root(root)
            .data_hash(data_hash)
            .creator_hash(creator_hash)
            .nonce(args.nonce)
            .index(args.index)
            .instruction();

        Ok(self.tx_builder(
            ix,
            Some(args.index),
            OnSuccess::ZeroLeaf(args.index),
            args.owner.pubkey(),
            &[&args.owner],
        ))
    }

    pub async fn redeem(&mut self, args: &LeafArgs) -> Result<()> {
        self.redeem_tx(args).await?.execute().await
    }

    pub async fn cancel_redeem_tx<'a>(
        &'a mut self,
        args: &'a LeafArgs,
    ) -> Result<TxBuilder<'a, MAX_DEPTH, MAX_BUFFER_SIZE>> {
        let root = self.decode_root().await?;

        let ix = CancelRedeemBuilder::new()
            .tree_config(self.authority())
            .leaf_owner(args.owner.pubkey())
            .merkle_tree(self.tree_pubkey())
            .voucher(self.voucher(args.nonce))
            .log_wrapper(SPL_NOOP_ID)
            .compression_program(SPL_ACCOUNT_COMPRESSION_ID)
            .root(root)
            .instruction();

        Ok(self.tx_builder(
            ix,
            Some(args.index),
            OnSuccess::UpdateLeaf(args),
            args.owner.pubkey(),
            &[&args.owner],
        ))
    }

    pub async fn cancel_redeem(&mut self, args: &LeafArgs) -> Result<()> {
        self.cancel_redeem_tx(args).await?.execute().await
    }

    pub fn decompress_v1_tx(
        &mut self,
        voucher: &Voucher,
        args: &LeafArgs,
    ) -> TxBuilder<'_, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let mint = decompress_mint_pda(voucher);
        let voucher_pda = self.voucher(args.nonce);

        let ix = DecompressV1Builder::new()
            .voucher(voucher_pda)
            .leaf_owner(args.owner.pubkey())
            .token_account(get_associated_token_address(&args.owner.pubkey(), &mint))
            .mint(mint)
            .mint_authority(decompress_mint_auth_pda(mint))
            .metadata_account(Metadata::find_pda(&mint).0)
            .master_edition(MasterEdition::find_pda(&mint).0)
            .token_metadata_program(mpl_token_metadata::ID)
            .token_program(spl_token::ID)
            .associated_token_program(spl_associated_token_account::ID)
            .log_wrapper(SPL_NOOP_ID)
            .metadata(args.metadata.clone())
            .instruction();

        self.tx_builder(
            ix,
            None,
            OnSuccess::Nothing,
            args.owner.pubkey(),
            &[&args.owner],
        )
    }

    pub async fn decompress_v1(&mut self, voucher: &Voucher, args: &LeafArgs) -> Result<()> {
        self.decompress_v1_tx(voucher, args).execute().await
    }

    pub fn set_tree_delegate_tx(
        &mut self,
        new_tree_delegate: &Keypair,
    ) -> TxBuilder<'_, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = SetTreeDelegateBuilder::new()
            .tree_config(self.authority())
            .tree_creator(self.creator_pubkey())
            .new_tree_delegate(new_tree_delegate.pubkey())
            .merkle_tree(self.tree_pubkey())
            .instruction();

        let tree_creator = clone_keypair(&self.tree_creator);
        let creator = self.creator_pubkey();
        self.tx_builder(
            ix,
            None,
            OnSuccess::SetTreeDelegate(clone_keypair(new_tree_delegate)),
            creator,
            &[&tree_creator],
        )
    }

    pub async fn set_tree_delegate(&mut self, new_tree_delegate: &Keypair) -> Result<()> {
        self.set_tree_delegate_tx(new_tree_delegate).execute().await
    }

    // The following methods provide convenience when reading data from accounts.
    pub async fn read_account(&mut self, key: Pubkey) -> Result<Account> {
        self.client
            .get_account(key)
            .await
            .map_err(Error::BanksClient)?
            .ok_or_else(|| Box::new(Error::AccountNotFound(key)))
    }

    pub async fn read_tree_config(&mut self) -> Result<TreeConfig> {
        let account = self.read_account(self.authority()).await?;
        TreeConfig::from_bytes(&account.data).map_err(|e| Box::new(Error::Io(e)))
    }

    pub async fn read_voucher(&mut self, nonce: u64) -> Result<Voucher> {
        let account = self.read_account(self.voucher(nonce)).await?;
        Voucher::from_bytes(&account.data).map_err(|e| Box::new(Error::Io(e)))
    }

    pub fn num_minted(&self) -> u64 {
        self.num_minted
    }

    pub fn inc_num_minted(&mut self) {
        self.num_minted += 1;
    }

    // Return a `LeafSchema` object for the given arguments.
    pub fn leaf_schema(&self, leaf: &LeafArgs) -> LeafSchema {
        let (data_hash, creator_hash) = compute_metadata_hashes(&leaf.metadata).unwrap();
        LeafSchema::V1 {
            id: get_asset_id(&self.tree_pubkey(), leaf.nonce),
            owner: leaf.owner.pubkey(),
            delegate: leaf.delegate.pubkey(),
            nonce: leaf.nonce,
            data_hash,
            creator_hash,
        }
    }

    pub fn leaf_node(&self, args: &LeafArgs) -> Result<Node> {
        Ok(self.leaf_schema(args).hash())
    }

    // Return a `Voucher` object with the field values we expect for the
    // given leaf arguments.
    pub fn expected_voucher(&self, leaf: &LeafArgs) -> Voucher {
        Voucher {
            discriminator: account_discriminator("Voucher"),
            leaf_schema: self.leaf_schema(leaf),
            index: leaf.index,
            merkle_tree: self.tree_pubkey(),
        }
    }

    // Return the expected value of the on-chain merkle tree root, based on the locally
    // computed proof generated by `self.proof_tree`.
    pub fn expected_root(&self) -> [u8; 32] {
        self.proof_tree.get_root()
    }

    pub async fn check_expected_root(&mut self) -> Result<()> {
        let root = self.decode_root().await?;

        if root != self.expected_root() {
            return Err(Box::new(Error::RootMismatch));
        }

        Ok(())
    }

    // Updates the inner `MerkleTree` when the given leaf has changed.
    pub fn update_leaf(&mut self, args: &LeafArgs) -> Result<()> {
        let node = self.leaf_node(args)?;
        self.proof_tree
            .add_leaf(node, usize::try_from(args.index).unwrap());
        Ok(())
    }

    // Updates the inner `MerkleTree` with the fact that we zeroed the leaf present
    // at the given index.
    pub fn zero_leaf(&mut self, index: u32) -> Result<()> {
        self.proof_tree
            .add_leaf([0u8; 32], usize::try_from(index).unwrap());
        Ok(())
    }

    pub fn proof_of_leaf(&self, index: u32) -> Vec<Node> {
        self.proof_tree
            .get_proof_of_leaf(usize::try_from(index).unwrap())
    }

    // Useful when adding proofs as additional accounts to an instruction.
    pub fn proof_of_leaf_metas(&self, index: u32) -> Vec<AccountMeta> {
        self.proof_of_leaf(index)
            .into_iter()
            .map(|node| AccountMeta::new_readonly(Pubkey::new_from_array(node), false))
            .collect()
    }

    pub fn set_decompression_tx(
        &mut self,
        decompressable_state: DecompressibleState,
    ) -> TxBuilder<'_, MAX_DEPTH, MAX_BUFFER_SIZE> {
        let ix = SetDecompressibleStateBuilder::new()
            .tree_config(self.authority())
            .tree_creator(self.creator_pubkey())
            .decompressable_state(decompressable_state)
            .instruction();

        let tree_creator = clone_keypair(&self.tree_creator);
        let creator = self.creator_pubkey();
        self.tx_builder(ix, None, OnSuccess::Nothing, creator, &[&tree_creator])
    }

    pub async fn enable_decompression(&mut self) -> Result<()> {
        self.set_decompression_tx(DecompressibleState::Enabled)
            .execute()
            .await
    }

    pub async fn disable_decompression(&mut self) -> Result<()> {
        self.set_decompression_tx(DecompressibleState::Disabled)
            .execute()
            .await
    }
}
