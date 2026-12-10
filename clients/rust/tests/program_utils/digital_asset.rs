#![allow(clippy::too_many_arguments)]

//! The parts of the Token Metadata digital-asset helper that the Bubblegum
//! tests use: creating a collection parent NFT and adding metadata delegates.

use mpl_token_metadata::{
    accounts::{MasterEdition, Metadata, MetadataDelegateRecord, TokenRecord},
    instructions::{CreateBuilder, DelegateBuilder, MintBuilder},
    types::{
        AuthorizationData, Collection, CollectionDetails, CreateArgs, Creator, DelegateArgs,
        MetadataDelegateRole, MintArgs, PrintSupply, TokenStandard,
    },
};
use solana_program::{instruction::Instruction, pubkey, pubkey::Pubkey};
use solana_program_test::{BanksClientError, ProgramTestContext};
use solana_sdk::{
    signature::{Keypair, Signer},
    transaction::Transaction,
};

use super::clone_keypair;

const COMPUTE_BUDGET_ID: Pubkey = pubkey!("ComputeBudget111111111111111111111111111111");

/// `ComputeBudgetInstruction::SetComputeUnitLimit` (discriminator 2).
fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2u8];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction::new_with_bytes(COMPUTE_BUDGET_ID, &data, vec![])
}

pub const DEFAULT_NAME: &str = "Digital Asset";
pub const DEFAULT_SYMBOL: &str = "DA";
pub const DEFAULT_URI: &str = "https://digital.asset.org";

// This represents a generic Metaplex Digital asset of various Token Standards.
#[derive(Debug)]
pub struct DigitalAsset {
    pub metadata: Pubkey,
    pub mint: Keypair,
    pub token: Option<Pubkey>,
    pub edition: Option<Pubkey>,
    pub token_record: Option<Pubkey>,
    pub token_standard: Option<TokenStandard>,
}

impl Default for DigitalAsset {
    fn default() -> Self {
        Self::new()
    }
}

impl DigitalAsset {
    pub fn new() -> Self {
        let mint = Keypair::new();
        let (metadata, _) = Metadata::find_pda(&mint.pubkey());

        Self {
            metadata,
            mint,
            token: None,
            edition: None,
            token_record: None,
            token_standard: None,
        }
    }

    pub fn dirty_clone(&self) -> Self {
        Self {
            metadata: self.metadata,
            mint: clone_keypair(&self.mint),
            token: self.token,
            edition: self.edition,
            token_record: self.token_record,
            token_standard: self.token_standard,
        }
    }

    pub async fn create_advanced(
        &mut self,
        context: &mut ProgramTestContext,
        token_standard: TokenStandard,
        name: String,
        symbol: String,
        uri: String,
        seller_fee_basis_points: u16,
        creators: Option<Vec<Creator>>,
        collection: Option<Collection>,
        collection_details: Option<CollectionDetails>,
        authorization_rules: Option<Pubkey>,
        print_supply: PrintSupply,
    ) -> Result<(), BanksClientError> {
        let payer_pubkey = context.payer.pubkey();
        let mint_pubkey = self.mint.pubkey();

        let mut builder = CreateBuilder::new();
        builder
            .metadata(self.metadata)
            .mint(self.mint.pubkey(), true)
            .authority(payer_pubkey)
            .payer(payer_pubkey)
            .update_authority(payer_pubkey, true)
            .spl_token_program(Some(spl_token::ID));

        let edition = match &token_standard {
            TokenStandard::NonFungible | TokenStandard::ProgrammableNonFungible => {
                let (edition, _) = MasterEdition::find_pda(&mint_pubkey);
                builder.master_edition(Some(edition));
                Some(edition)
            }
            _ => None,
        };

        let create_ix = builder
            .create_args(CreateArgs::V1 {
                name,
                symbol,
                uri,
                seller_fee_basis_points,
                creators,
                collection,
                uses: None,
                decimals: Some(0),
                print_supply: Some(print_supply),
                collection_details,
                is_mutable: true,
                primary_sale_happened: false,
                rule_set: authorization_rules,
                token_standard,
            })
            .instruction();

        let compute_ix = set_compute_unit_limit(800_000);

        let tx = Transaction::new_signed_with_payer(
            &[compute_ix, create_ix],
            Some(&context.payer.pubkey()),
            &[&context.payer, &self.mint],
            context.last_blockhash,
        );

        self.edition = edition;
        self.token_standard = Some(token_standard);

        context.banks_client.process_transaction(tx).await
    }

    pub async fn mint(
        &mut self,
        context: &mut ProgramTestContext,
        authorization_rules: Option<Pubkey>,
        authorization_data: Option<AuthorizationData>,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let payer_pubkey = context.payer.pubkey();
        let token = spl_associated_token_account::get_associated_token_address(
            &payer_pubkey,
            &self.mint.pubkey(),
        );

        let (token_record, _) = TokenRecord::find_pda(&self.mint.pubkey(), &token);

        let token_record_opt = if matches!(
            self.token_standard,
            Some(TokenStandard::ProgrammableNonFungible)
        ) {
            Some(token_record)
        } else {
            None
        };

        let mint_ix = MintBuilder::new()
            .token(token)
            .token_record(Some(token_record))
            .token_owner(Some(payer_pubkey))
            .metadata(self.metadata)
            .mint(self.mint.pubkey())
            .payer(payer_pubkey)
            .authority(payer_pubkey)
            .master_edition(self.edition)
            .authorization_rules(authorization_rules)
            .mint_args(MintArgs::V1 {
                amount,
                authorization_data,
            })
            .instruction();

        let compute_ix = set_compute_unit_limit(800_000);

        let tx = Transaction::new_signed_with_payer(
            &[compute_ix, mint_ix],
            Some(&context.payer.pubkey()),
            &[&context.payer],
            context.last_blockhash,
        );

        context.banks_client.process_transaction(tx).await.map(|_| {
            self.token = Some(token);
            self.token_record = token_record_opt;
        })
    }

    pub async fn create_and_mint_collection_parent(
        &mut self,
        context: &mut ProgramTestContext,
        token_standard: TokenStandard,
        amount: u64,
        collection_details: Option<CollectionDetails>,
    ) -> Result<(), BanksClientError> {
        self.create_advanced(
            context,
            token_standard,
            String::from(DEFAULT_NAME),
            String::from(DEFAULT_SYMBOL),
            String::from(DEFAULT_URI),
            500,
            None,
            None,
            collection_details,
            None,
            PrintSupply::Zero,
        )
        .await?;

        self.mint(context, None, None, amount).await
    }

    /// Adds a metadata delegate (`CollectionV1` or `DataV1`) and returns the
    /// address of its `MetadataDelegateRecord`.
    pub async fn delegate(
        &mut self,
        context: &mut ProgramTestContext,
        payer: Keypair,
        delegate: Pubkey,
        args: DelegateArgs,
    ) -> Result<Option<Pubkey>, BanksClientError> {
        let role = match args {
            DelegateArgs::CollectionV1 { .. } => MetadataDelegateRole::Collection,
            DelegateArgs::DataV1 { .. } => MetadataDelegateRole::Data,
            _ => unimplemented!("only CollectionV1 and DataV1 delegates are used by these tests"),
        };

        let (delegate_record, _) =
            MetadataDelegateRecord::find_pda(&self.mint.pubkey(), role, &payer.pubkey(), &delegate);

        let delegate_ix = DelegateBuilder::new()
            .delegate_record(Some(delegate_record))
            .delegate(delegate)
            .mint(self.mint.pubkey())
            .metadata(self.metadata)
            .payer(payer.pubkey())
            .authority(payer.pubkey())
            .master_edition(self.edition)
            .token(self.token)
            .spl_token_program(Some(spl_token::ID))
            .delegate_args(args)
            .instruction();

        let compute_ix = set_compute_unit_limit(400_000);

        let tx = Transaction::new_signed_with_payer(
            &[compute_ix, delegate_ix],
            Some(&payer.pubkey()),
            &[&payer],
            context.last_blockhash,
        );

        context.banks_client.process_transaction(tx).await?;
        Ok(Some(delegate_record))
    }
}
