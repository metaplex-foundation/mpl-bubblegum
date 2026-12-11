/* eslint-disable no-await-in-loop */
import {
  create,
  createCollection,
  execute,
  findAssetSignerPda,
} from '@metaplex-foundation/mpl-core';
import {
  createNoopSigner,
  defaultPublicKey,
  generateSigner,
  publicKey,
  sol,
  some,
  none,
} from '@metaplex-foundation/umi';
import test from 'ava';
import { fetchMerkleTree } from '@metaplex-foundation/spl-account-compression';
import {
  setComputeUnitLimit,
  transferSol,
} from '@metaplex-foundation/mpl-toolbox';
import {
  MetadataArgsV2Args,
  findLeafAssetIdPda,
  mintV2,
  parseLeafFromMintV2Transaction,
} from '../src';
import { createTreeV2, createUmi } from './_setup';

test('it can parse the leaf from mintV2 instructions', async (t) => {
  // Given an empty Bubblegum tree.
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;
  const merkleTreeAccount = await fetchMerkleTree(umi, merkleTree);
  t.is(merkleTreeAccount.tree.sequenceNumber, 0n);
  t.is(merkleTreeAccount.tree.activeIndex, 0n);
  t.is(merkleTreeAccount.tree.bufferSize, 1n);
  t.is(merkleTreeAccount.tree.rightMostPath.index, 0);
  t.is(merkleTreeAccount.tree.rightMostPath.leaf, defaultPublicKey());

  // When we mint a new NFT from the tree using the following metadata.
  const metadata: MetadataArgsV2Args = {
    name: 'My NFT',
    uri: 'https://example.com/my-nft.json',
    sellerFeeBasisPoints: 500, // 5%
    collection: none(),
    creators: [],
  };

  // Test with 10 different leaves to be sure they increment correctly.
  for (let nonce = 0; nonce < 10; nonce += 1) {
    const { signature } = await mintV2(umi, {
      leafOwner,
      merkleTree,
      metadata,
    }).sendAndConfirm(umi, { confirm: { commitment: 'confirmed' } });
    const leaf = await parseLeafFromMintV2Transaction(umi, signature);
    const assetId = findLeafAssetIdPda(umi, { merkleTree, leafIndex: nonce });

    t.is(leafOwner, leaf.owner);
    t.is(Number(leaf.nonce), nonce);
    t.is(leaf.id, assetId[0]);
  }
});

test('it can parse the leaf from mintV2 to collection instructions', async (t) => {
  // Given an empty Bubblegum tree.
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;
  const merkleTreeAccount = await fetchMerkleTree(umi, merkleTree);
  t.is(merkleTreeAccount.tree.sequenceNumber, 0n);
  t.is(merkleTreeAccount.tree.activeIndex, 0n);
  t.is(merkleTreeAccount.tree.bufferSize, 1n);
  t.is(merkleTreeAccount.tree.rightMostPath.index, 0);
  t.is(merkleTreeAccount.tree.rightMostPath.leaf, defaultPublicKey());

  // And a Collection NFT.
  const coreCollection = generateSigner(umi);
  const collectionUpdateAuthority = generateSigner(umi);
  await createCollection(umi, {
    collection: coreCollection,
    updateAuthority: collectionUpdateAuthority.publicKey,
    name: 'Test Collection',
    uri: 'https://example.com/collection.json',
    plugins: [
      {
        type: 'BubblegumV2',
      },
    ],
  }).sendAndConfirm(umi);

  // When we mint a new NFT from the tree using the following metadata.
  const metadata: MetadataArgsV2Args = {
    name: 'My NFT',
    uri: 'https://example.com/my-nft.json',
    sellerFeeBasisPoints: 550, // 5.5%
    collection: some(coreCollection.publicKey),
    creators: [],
  };

  // Test with 10 different leaves to be sure they increment correctly.
  for (let nonce = 0; nonce < 10; nonce += 1) {
    const { signature } = await mintV2(umi, {
      collectionAuthority: collectionUpdateAuthority,
      leafOwner,
      merkleTree,
      coreCollection: coreCollection.publicKey,
      metadata,
    }).sendAndConfirm(umi);

    const leaf = await parseLeafFromMintV2Transaction(umi, signature);
    const assetId = findLeafAssetIdPda(umi, { merkleTree, leafIndex: nonce });

    t.is(leafOwner, leaf.owner);
    t.is(Number(leaf.nonce), nonce);
    t.is(leaf.id, assetId[0]);
  }
});

test('it can parse the leaf schema from mintV2 when Bubblegum instruction is not the only instruction', async (t) => {
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;

  const coreCollection = generateSigner(umi);
  const collectionUpdateAuthority = generateSigner(umi);
  await createCollection(umi, {
    collection: coreCollection,
    updateAuthority: collectionUpdateAuthority.publicKey,
    name: 'Test Collection',
    uri: 'https://example.com/collection.json',
    plugins: [
      {
        type: 'BubblegumV2',
      },
    ],
  }).sendAndConfirm(umi);

  const metadata: MetadataArgsV2Args = {
    name: 'My NFT',
    uri: 'https://example.com/my-nft.json',
    sellerFeeBasisPoints: 550, // 5.5%
    collection: some(coreCollection.publicKey),
    creators: [],
  };

  const computeIxBuilder = setComputeUnitLimit(umi, { units: 1_000_000 });

  const mintBuilder = await mintV2(umi, {
    collectionAuthority: collectionUpdateAuthority,
    leafOwner,
    merkleTree,
    coreCollection: coreCollection.publicKey,
    metadata,
  });

  const { signature } = await computeIxBuilder
    .add(mintBuilder)
    .sendAndConfirm(umi);

  const leaf = await parseLeafFromMintV2Transaction(umi, signature);
  const assetId = findLeafAssetIdPda(umi, { merkleTree, leafIndex: 0 });

  t.is(leafOwner, leaf.owner);
  t.is(Number(leaf.nonce), 0);
  t.is(leaf.id, assetId[0]);
});

test('it can parse the leaf from mintV2 called via mpl-core execute (CPI)', async (t) => {
  // Given an empty Bubblegum tree.
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;

  // And a Core asset to use with execute.
  const asset = generateSigner(umi);
  await create(umi, {
    asset,
    name: 'Test Asset',
    uri: 'https://example.com/asset.json',
  }).sendAndConfirm(umi);

  // When we mint a new NFT via mpl-core execute (CPI into Bubblegum).
  const metadata: MetadataArgsV2Args = {
    name: 'My NFT',
    uri: 'https://example.com/my-nft.json',
    sellerFeeBasisPoints: 500, // 5%
    collection: none(),
    creators: [],
  };

  const assetSignerPda = findAssetSignerPda(umi, {
    asset: asset.publicKey,
  });

  const mintBuilder = mintV2(umi, {
    leafOwner,
    merkleTree,
    metadata,
  });

  const { signature } = await execute(umi, {
    asset,
    instructions: mintBuilder,
    signers: [createNoopSigner(publicKey(assetSignerPda))],
  }).sendAndConfirm(umi);

  // Then the leaf can be parsed from the CPI transaction.
  const leaf = await parseLeafFromMintV2Transaction(umi, signature);
  const assetId = findLeafAssetIdPda(umi, { merkleTree, leafIndex: 0 });

  t.is(leafOwner, leaf.owner);
  t.is(Number(leaf.nonce), 0);
  t.is(leaf.id, assetId[0]);
});

test('it does not mistake the CPI mintV2 instruction data for the leaf', async (t) => {
  // Given an empty Bubblegum tree and a Core asset to use with execute.
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;
  const asset = generateSigner(umi);
  await create(umi, {
    asset,
    name: 'Test Asset',
    uri: 'https://example.com/asset.json',
  }).sendAndConfirm(umi);

  // And metadata whose serialized mintV2 arguments also happen to deserialize as a
  // LeafSchema: a 1-character name (u32 length 1 == LeafSchema::V2 tag) and enough
  // bytes to fill a V2 leaf.
  const metadata: MetadataArgsV2Args = {
    name: 'A',
    uri: `https://example.com/${'x'.repeat(100)}`,
    sellerFeeBasisPoints: 500,
    collection: none(),
    creators: [
      { address: generateSigner(umi).publicKey, verified: false, share: 100 },
      { address: generateSigner(umi).publicKey, verified: false, share: 0 },
      { address: generateSigner(umi).publicKey, verified: false, share: 0 },
    ],
  };

  // When we mint via mpl-core execute (CPI into Bubblegum).
  const assetSignerPda = findAssetSignerPda(umi, { asset: asset.publicKey });
  const { signature } = await execute(umi, {
    asset,
    instructions: mintV2(umi, { leafOwner, merkleTree, metadata }),
    signers: [createNoopSigner(publicKey(assetSignerPda))],
  }).sendAndConfirm(umi);

  // Then the parsed leaf is the one logged by Bubblegum, not the instruction data.
  const leaf = await parseLeafFromMintV2Transaction(umi, signature);
  const assetId = findLeafAssetIdPda(umi, { merkleTree, leafIndex: 0 });

  t.is(leaf.__kind, 'V2');
  t.is(leafOwner, leaf.owner);
  t.is(Number(leaf.nonce), 0);
  t.is(leaf.id, assetId[0]);
});

test('it does not parse a leaf from a failed mintV2 transaction', async (t) => {
  // Given an empty Bubblegum tree.
  const umi = await createUmi();
  const merkleTree = await createTreeV2(umi);
  const leafOwner = generateSigner(umi).publicKey;

  // When a mintV2 lands in a transaction that fails after the mint ran.
  const { signature, result } = await mintV2(umi, {
    leafOwner,
    merkleTree,
    metadata: {
      name: 'My NFT',
      uri: 'https://example.com/my-nft.json',
      sellerFeeBasisPoints: 500,
      collection: none(),
      creators: [],
    },
  })
    .add(
      transferSol(umi, {
        destination: generateSigner(umi).publicKey,
        amount: sol(1_000_000),
      })
    )
    .sendAndConfirm(umi, { send: { skipPreflight: true } });
  t.truthy(result.value.err);

  // Then no leaf is parsed from it.
  await t.throwsAsync(parseLeafFromMintV2Transaction(umi, signature), {
    message: 'Transaction failed, no leaf was minted',
  });
});
