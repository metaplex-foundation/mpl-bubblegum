import {
  CompiledInstruction,
  Context,
  Pda,
  PublicKey,
  TransactionSignature,
} from '@metaplex-foundation/umi';
import { publicKey, string, u64 } from '@metaplex-foundation/umi/serializers';
import {
  LeafSchema,
  MPL_BUBBLEGUM_PROGRAM_ID,
  getLeafSchemaSerializer,
} from './generated';

export function findLeafAssetIdPda(
  context: Pick<Context, 'programs' | 'eddsa'>,
  seeds: {
    merkleTree: PublicKey;
    leafIndex: number | bigint;
  }
): Pda {
  const programId = context.programs.getPublicKey(
    'mplBubblegum',
    MPL_BUBBLEGUM_PROGRAM_ID
  );
  return context.eddsa.findPda(programId, [
    string({ size: 'variable' }).serialize('asset'),
    publicKey().serialize(seeds.merkleTree),
    u64().serialize(seeds.leafIndex),
  ]);
}

export async function parseLeafFromMintV1Transaction(
  context: Pick<Context, 'programs' | 'eddsa' | 'rpc'>,
  signature: TransactionSignature
): Promise<LeafSchema> {
  const transaction = await context.rpc.getTransaction(signature);
  const innerInstructions = transaction?.meta.innerInstructions;

  if (innerInstructions) {
    const leaf = getLeafSchemaSerializer().deserialize(
      innerInstructions[0].instructions[0].data.slice(8)
    );
    return leaf[0];
  }

  throw new Error('Could not parse leaf from transaction');
}

export async function parseLeafFromMintToCollectionV1Transaction(
  context: Pick<Context, 'programs' | 'eddsa' | 'rpc'>,
  signature: TransactionSignature
): Promise<LeafSchema> {
  const transaction = await context.rpc.getTransaction(signature);
  if (!transaction) {
    throw new Error('Could not get transaction from signature');
  }

  const bubblegumProgramId = context.programs.getPublicKey(
    'mplBubblegum',
    MPL_BUBBLEGUM_PROGRAM_ID
  );

  // Find the outer instruction that invokes the Bubblegum program.
  const instructionIndex = transaction.message.instructions.findIndex(
    (ix) => transaction.message.accounts[ix.programIndex] === bubblegumProgramId
  );

  if (instructionIndex === -1) {
    throw new Error('Could not find mplBubblegum instruction');
  }

  // Find the corresponding inner instruction group for that instruction index.
  const innerInstructions = transaction.meta?.innerInstructions;
  if (innerInstructions) {
    const inner = innerInstructions.find((ix) => ix.index === instructionIndex);

    if (!inner || !inner.instructions[0]) {
      throw new Error('Could not find matching inner instruction');
    }

    const instructionData = inner.instructions[0].data;
    const leaf = getLeafSchemaSerializer().deserialize(
      instructionData.slice(8) // Skip discriminator
    );

    return leaf[0];
  }

  throw new Error('Could not parse leaf from transaction');
}

const MINT_V2_DISCRIMINATOR = [120, 121, 23, 146, 173, 110, 199, 205];

// Prefix written by Bubblegum's `wrap_application_data_v1` before the borsh `LeafSchema`:
// [0] AccountCompressionEvent::ApplicationData (1)
// [1] ApplicationDataEvent::V1 (0)
// [2..6] u32 length of application_data
// [6] BubblegumEventType::LeafSchemaEvent (1)
// [7] Version
const LEAF_EVENT_PREFIX_LENGTH = 8;

function isLeafSchemaEvent(data: Uint8Array): boolean {
  return (
    data.length > LEAF_EVENT_PREFIX_LENGTH &&
    data[0] === 1 &&
    data[1] === 0 &&
    data[6] === 1
  );
}

function isMintV2(data: Uint8Array): boolean {
  return MINT_V2_DISCRIMINATOR.every((byte, i) => data[i] === byte);
}

/**
 * Parses the leaf minted by a `mintV2` instruction, whether Bubblegum is invoked
 * as a top-level instruction or via CPI (e.g. mpl-core `execute`).
 *
 * The leaf is taken from the first `LeafSchemaEvent` logged through mpl-noop after a
 * Bubblegum `mintV2` invocation. If the transaction mints more than once, the first
 * minted leaf is returned. Throws if the transaction failed, since a failed transaction
 * can still record the leaf event even though nothing was minted.
 */
export async function parseLeafFromMintV2Transaction(
  context: Pick<Context, 'programs' | 'eddsa' | 'rpc'>,
  signature: TransactionSignature
): Promise<LeafSchema> {
  const transaction = await context.rpc.getTransaction(signature);
  if (!transaction) {
    throw new Error('Could not get transaction from signature');
  }
  if (transaction.meta?.err) {
    throw new Error('Transaction failed, no leaf was minted');
  }

  const bubblegumProgramId = context.programs.getPublicKey(
    'mplBubblegum',
    MPL_BUBBLEGUM_PROGRAM_ID
  );
  const noopProgramId = context.programs.getPublicKey(
    'mplNoop',
    'mnoopTCrg4p8ry25e4bcWA9XZjbNjMTfgYVGGEdRsf3'
  );

  // Program indexes may point into address lookup tables (v0 transactions).
  const accounts = [
    ...transaction.message.accounts,
    ...(transaction.meta?.loadedAddresses?.writable ?? []),
    ...(transaction.meta?.loadedAddresses?.readonly ?? []),
  ];
  const isBubblegumMintV2 = (ix: CompiledInstruction) =>
    accounts[ix.programIndex] === bubblegumProgramId && isMintV2(ix.data);

  // Inner instructions are grouped per top-level instruction and listed in
  // execution order, so a leaf event belongs to the closest preceding Bubblegum call.
  const leafEventIx = (transaction.meta?.innerInstructions ?? [])
    .map((group) => {
      const outer = transaction.message.instructions[group.index];
      let inMint = outer !== undefined && isBubblegumMintV2(outer);
      return group.instructions.find((ix) => {
        const programId = accounts[ix.programIndex];
        if (programId === bubblegumProgramId) {
          inMint = isMintV2(ix.data);
          return false;
        }
        return (
          inMint && programId === noopProgramId && isLeafSchemaEvent(ix.data)
        );
      });
    })
    .find((ix) => ix !== undefined);

  if (leafEventIx) {
    const [leaf] = getLeafSchemaSerializer().deserialize(
      leafEventIx.data.slice(LEAF_EVENT_PREFIX_LENGTH)
    );
    return leaf;
  }

  throw new Error('Could not parse leaf from transaction');
}
