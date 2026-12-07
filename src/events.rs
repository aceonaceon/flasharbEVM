//! Log decoding. Only the fields the detector needs are decoded.

use alloy::primitives::{b256, Address, B256, U256};
use alloy::rpc::types::Log;
use alloy::sol_types::SolEvent;

alloy::sol! {
    event Mint(address sender, address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
    event Burn(address indexed owner, int24 indexed tickLower, int24 indexed tickUpper, uint128 amount, uint256 amount0, uint256 amount1);
    event ModifyLiquidity(bytes32 indexed id, address indexed sender, int24 tickLower, int24 tickUpper, int256 liquidityDelta, bytes32 salt);
}

/// Swap(address,address,int256,int256,uint160,uint128,int24): Uniswap v3, Algebra (Camelot v3), Aero CL.
pub const SWAP_V3: B256 = b256!("c42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67");
/// Sync(uint112,uint112): Uniswap v2 forks.
pub const SYNC_V2: B256 = b256!("1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1");
/// Swap(address,uint256,uint256,uint256,uint256,address): Uniswap v2 forks. Only read to
/// measure the real fee of v2 pools whose fee was guessed (it follows the pool's Sync).
pub const SWAP_V2: B256 = b256!("d78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822");
/// Sync(uint256,uint256): Velodrome-style v2 pools (Aero v2).
pub const SYNC_U256: B256 = b256!("cf2aa50876cdfbb541206f89af0ee78d44a2abf8d328e37fa4917f982149848a");

/// Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128): PancakeSwap v3
/// (two extra protocol-fee fields at the end; the fields we read sit at the same offsets).
pub const SWAP_PANCAKE_V3: B256 = b256!("19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83");

/// Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24): Uniswap v4 PoolManager.
/// Decoded like a v3 swap (same post-swap sqrtPrice and liquidity), keyed by a synthetic
/// pool address made from the pool id (see `v4_pool_address`).
pub const SWAP_V4: B256 = b256!("40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f");

/// Topics the detector reads.
pub const TOPICS: [B256; 7] = [
    SWAP_V3, SWAP_PANCAKE_V3, SYNC_V2, SYNC_U256, SWAP_V2, Mint::SIGNATURE_HASH, Burn::SIGNATURE_HASH,
];

/// Include the PoolManager events when v4 is enabled.
pub fn log_topics(with_v4: bool) -> Vec<B256> {
    let mut t = TOPICS.to_vec();
    if with_v4 {
        t.extend([SWAP_V4, ModifyLiquidity::SIGNATURE_HASH]);
    }
    t
}

#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Post-swap state of a concentrated-liquidity pool. `sender` is the address
    /// that called `swap` on the pool (a router or a bot contract).
    Cl { sqrt_price_x96: f64, liquidity: u128, tick: i32, fee: Option<u32>, sender: Address },
    Liquidity { lower: i32, upper: i32, delta: i128 },
    /// New reserves of a v2 pool.
    V2 { r0: f64, r1: f64 },
    /// Amounts of a v2 swap (emitted right after the Sync with the post-swap reserves).
    V2Swap { in0: f64, in1: f64, out0: f64, out1: f64 },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolEvent {
    pub block: u64,
    pub tx_index: u64,
    pub log_index: u64,
    pub tx_hash: B256,
    pub pool: Address,
    pub update: Update,
    /// v4 only: (pool id, contract that emitted the log). Only logs from the configured
    /// PoolManager may be used; anyone can emit an event with this topic.
    pub v4: Option<(B256, Address)>,
}

/// The address a v4 pool goes by in the ledger and detector: the last 20 bytes of its id.
pub fn v4_pool_address(id: B256) -> Address {
    Address::from_slice(&id[12..])
}

pub fn u256_to_f64(v: U256) -> f64 {
    v.as_limbs()
        .iter()
        .enumerate()
        .map(|(i, limb)| *limb as f64 * 2f64.powi(64 * i as i32))
        .sum()
}

fn word(data: &[u8], i: usize) -> Option<U256> {
    data.get(i * 32..(i + 1) * 32).map(U256::from_be_slice)
}

/// Signed ABI words must be sign-extended, including negative bitmap/tick indices.
pub(crate) fn signed_net(word: &[u8]) -> Option<i128> {
    let v = i128::from_be_bytes(word.get(16..32)?.try_into().ok()?);
    word[..16].iter().all(|&b| b == if v < 0 { 0xff } else { 0 }).then_some(v)
}

fn signed_tick(word: &[u8]) -> Option<i32> {
    let t = i32::try_from(signed_net(word)?).ok()?;
    (-887272..=887272).contains(&t).then_some(t)
}

/// Decode one RPC log. Returns None for logs we don't track or that are malformed.
pub fn decode(log: &Log) -> Option<PoolEvent> {
    let topics = log.topics();
    let t0 = *topics.first()?;
    let data = log.data().data.as_ref();
    let v4 = if t0 == SWAP_V4 || t0 == ModifyLiquidity::SIGNATURE_HASH {
        Some((*topics.get(1)?, log.address()))
    } else {
        None
    };
    let update = if t0 == SWAP_V3 || t0 == SWAP_PANCAKE_V3 || t0 == SWAP_V4 {
        if topics.len() < 3 {
            return None;
        }
        let sender = Address::from_word(topics[if v4.is_some() { 2 } else { 1 }]);
        let fee = if v4.is_some() {
            let fee = u32::try_from(word(data, 5)?).ok()?;
            if fee > 1_000_000 {
                return None;
            }
            Some(fee)
        } else {
            None
        };
        Update::Cl {
            sqrt_price_x96: u256_to_f64(word(data, 2)?),
            liquidity: u128::try_from(word(data, 3)?).ok()?,
            tick: signed_tick(data.get(128..160)?)?,
            fee,
            sender,
        }
    } else if t0 == Mint::SIGNATURE_HASH || t0 == Burn::SIGNATURE_HASH {
        let mint = t0 == Mint::SIGNATURE_HASH;
        if data.len() < (3 + usize::from(mint)) * 32 { return None; }
        let amount = i128::try_from(u128::try_from(word(data, usize::from(mint))?).ok()?).ok()?;
        Update::Liquidity {
            lower: signed_tick(topics.get(2)?.as_slice())?,
            upper: signed_tick(topics.get(3)?.as_slice())?,
            delta: if mint { amount } else { -amount },
        }
    } else if t0 == ModifyLiquidity::SIGNATURE_HASH {
        if topics.len() < 3 || data.len() < 4 * 32 { return None; }
        Update::Liquidity {
            lower: signed_tick(data.get(..32)?)?,
            upper: signed_tick(data.get(32..64)?)?,
            delta: signed_net(data.get(64..96)?)?,
        }
    } else if t0 == SYNC_V2 || t0 == SYNC_U256 {
        Update::V2 { r0: u256_to_f64(word(data, 0)?), r1: u256_to_f64(word(data, 1)?) }
    } else if t0 == SWAP_V2 {
        if data.len() < 4 * 32 {
            return None;
        }
        Update::V2Swap {
            in0: u256_to_f64(word(data, 0)?),
            in1: u256_to_f64(word(data, 1)?),
            out0: u256_to_f64(word(data, 2)?),
            out1: u256_to_f64(word(data, 3)?),
        }
    } else {
        return None;
    };
    Some(PoolEvent {
        block: log.block_number?,
        tx_index: log.transaction_index?,
        log_index: log.log_index?,
        tx_hash: log.transaction_hash?,
        pool: v4.map_or(log.address(), |(id, _)| v4_pool_address(id)),
        update,
        v4,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{keccak256, Bytes, LogData};

    #[test]
    fn topic_constants_match_signatures() {
        assert_eq!(keccak256("Swap(address,address,int256,int256,uint160,uint128,int24)"), SWAP_V3);
        assert_eq!(
            keccak256("Swap(address,address,int256,int256,uint160,uint128,int24,uint128,uint128)"),
            SWAP_PANCAKE_V3
        );
        assert_eq!(keccak256("Sync(uint112,uint112)"), SYNC_V2);
        assert_eq!(keccak256("Sync(uint256,uint256)"), SYNC_U256);
        assert_eq!(keccak256("Swap(address,uint256,uint256,uint256,uint256,address)"), SWAP_V2);
        assert_eq!(keccak256("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)"), SWAP_V4);
    }

    fn mk_log(topics: Vec<B256>, data: Vec<u8>) -> Log {
        let pool: Address = "0x00000000000000000000000000000000000000aa".parse().unwrap();
        Log {
            inner: alloy::primitives::Log {
                address: pool,
                data: LogData::new_unchecked(topics, Bytes::from(data)),
            },
            block_hash: None,
            block_number: Some(7),
            block_timestamp: None,
            transaction_hash: Some(B256::repeat_byte(1)),
            transaction_index: Some(3),
            log_index: Some(9),
            removed: false,
        }
    }

    fn be(v: U256) -> [u8; 32] {
        v.to_be_bytes()
    }

    #[test]
    fn decodes_v3_swap() {
        let sender: Address = "0x00000000000000000000000000000000000000bb".parse().unwrap();
        let mut data = Vec::new();
        // amount0 = -5 (two's complement), amount1 = 10
        data.extend_from_slice(&be(U256::MAX - U256::from(4)));
        data.extend_from_slice(&be(U256::from(10)));
        data.extend_from_slice(&be(U256::from(1u128 << 96)));
        data.extend_from_slice(&be(U256::from(123_456u64)));
        data.extend_from_slice(&be(U256::from(0)));
        let log = mk_log(vec![SWAP_V3, sender.into_word(), B256::ZERO], data);
        let ev = decode(&log).unwrap();
        assert_eq!(ev.block, 7);
        assert_eq!(ev.tx_index, 3);
        match ev.update {
            Update::Cl { sqrt_price_x96, liquidity, tick, fee, sender: s } => {
                assert_eq!(sqrt_price_x96, 2f64.powi(96));
                assert_eq!((liquidity, tick, fee), (123_456, 0, None));
                assert_eq!(s, sender);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn decodes_liquidity_changes_in_native_tick_order() {
        let lower = B256::from(be(U256::MAX - U256::from(9)));
        let upper = B256::from(be(U256::from(20)));
        let amount = be(U256::from(123));
        for (topic, delta) in [(Mint::SIGNATURE_HASH, 123), (Burn::SIGNATURE_HASH, -123)] {
            let mut data = Vec::new();
            if delta > 0 { data.extend_from_slice(&[0; 32]); }
            data.extend_from_slice(&amount);
            data.extend_from_slice(&[0; 64]);
            let ev = decode(&mk_log(vec![topic, B256::ZERO, lower, upper], data)).unwrap();
            assert_eq!(ev.update, Update::Liquidity { lower: -10, upper: 20, delta });
            assert!(ev.v4.is_none());
        }
        let id = B256::repeat_byte(2);
        let mut data = lower.as_slice().to_vec();
        data.extend_from_slice(upper.as_slice());
        data.extend_from_slice(&be(U256::MAX)); // signed delta -1
        data.extend_from_slice(&[0; 32]);
        let ev = decode(&mk_log(vec![ModifyLiquidity::SIGNATURE_HASH, id, B256::ZERO], data)).unwrap();
        assert_eq!(ev.pool, v4_pool_address(id));
        assert_eq!(ev.update, Update::Liquidity { lower: -10, upper: 20, delta: -1 });
    }

    #[test]
    fn decodes_sync_and_rejects_short_data() {
        let mut data = Vec::new();
        data.extend_from_slice(&be(U256::from(1000)));
        data.extend_from_slice(&be(U256::from(2000)));
        let ev = decode(&mk_log(vec![SYNC_V2], data)).unwrap();
        assert_eq!(ev.update, Update::V2 { r0: 1000.0, r1: 2000.0 });
        assert!(decode(&mk_log(vec![SYNC_V2], vec![0u8; 10])).is_none());
        assert!(decode(&mk_log(vec![B256::ZERO], vec![0u8; 64])).is_none());
    }

    #[test]
    fn decodes_v4_swap_under_a_synthetic_address() {
        let id = B256::repeat_byte(0x42);
        let sender: Address = "0x00000000000000000000000000000000000000bb".parse().unwrap();
        let mut data = Vec::new();
        for w in [U256::from(1), U256::from(2), U256::from(1u128 << 96), U256::from(777u64), U256::MAX, U256::from(625)] {
            data.extend_from_slice(&be(w));
        }
        let ev = decode(&mk_log(vec![SWAP_V4, id, sender.into_word()], data)).unwrap();
        assert_eq!(ev.pool, v4_pool_address(id));
        assert_eq!(ev.v4.unwrap().0, id);
        assert_eq!(ev.update, Update::Cl { sqrt_price_x96: 2f64.powi(96), liquidity: 777, tick: -1, fee: Some(625), sender });
    }

    #[test]
    fn u256_conversion_handles_high_limbs() {
        let v = U256::from(1u8) << 200;
        assert_eq!(u256_to_f64(v), 2f64.powi(200));
    }
}
