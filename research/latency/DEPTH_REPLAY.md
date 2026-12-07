# Step 0 depth replay

Python port of the Rust AMM model. All three gross figures are USD after swap fees, before gas, on the rival’s directed route at the end of block n−1.
Ticks use ±50 spacings from slot0.tick, zero depth outside that range, and 60 golden-section iterations. Fee pairs show ledger / modeled charged fee in ppm. V3 uses fee(). V4 uses slot0.lpFee, falling back to the ledger when zero. The v4 protocol fee is excluded by this convention.
WETH uses the transaction’s replay ETH/USD mark. Stables use $1. Other start tokens use the route spot price to the first USD anchor.

| Tx | Block n−1 | Ordered pools · direction · fees (ledger / charged) | Sim n−1 USD | Capped USD | Uncapped USD | Ticks USD | Ticks/sim | Within 30%? |
|---|---:|---|---:|---:|---:|---:|---:|---|
| 0x02bf3a953c | 530253509 | uniswap_v3 `0xc6962004f452be9203591991d15f6b388e09e8d0` 0→1 500 / 500<br>uniswap_v3 `0x0e4831319a50228b9e450861297ab92dee15b44f` 1→0 500 / 500<br>uniswap_v3 `0x2f5e87c9312fa29aed5c179e456625d79015299c` 0→1 500 / 500 | N/A (revert) | 4.0116 | 286.7963 | 291.4297 | N/A | N/A |
| 0x092db55778 | 530253959 | uniswap_v4 `v4:0xbba37ba8332b43a358eb31e6059e2c5f82e2a6c9e615ebd1785119fff4871552` 0→1 15 / 15<br>uniswap_v3 `0xc31e54c7a869b9fcbecc14363cf510d1c41fa443` 1→0 500 / 500<br>uniswap_v3 `0xc6962004f452be9203591991d15f6b388e09e8d0` 0→1 500 / 500 | 41.3242 | 2.0469 | 38.0322 | 39.5959 | 0.9582× | yes |
| 0x0527a85086 | 530254099 | uniswap_v3 `0x149e36e72726e0bcea5c59d40df2c43f60f5a22d` 1→0 3000 / 3000<br>uniswap_v3 `0xac70bd92f89e6739b3a08db9b6081a923912f73d` 0→1 500 / 500<br>uniswap_v3 `0xc31e54c7a869b9fcbecc14363cf510d1c41fa443` 1→0 500 / 500 | 16.4571 | 1.2455 | 12.7473 | 16.4618 | 1.0003× | yes |
| 0x05853e9825 | 530253480 | uniswap_v4 `v4:0xac1a6a6ffb1ba5530446b596b238970352a762e216260b5f63b8bcae56874ed8` 1→0 47 / 47<br>sushi_v3 `0xf3eb87c1f6020982173c908e7eb31aa66c1f0296` 1→0 500 / 500<br>sushi_v3 `0x4d1576158518dd61924218446c1057cf03138d57` 0→1 3000 / 3000 | 12.7756 | 1.8666 | 12.4263 | 12.4264 | 0.9727× | yes |
| 0x04a9e665b0 | 530253466 | uniswap_v3 `0xc6f780497a95e246eb9449f5e4770916dcd6396a` 0→1 500 / 500<br>uniswap_v3 `0xcda53b1f66614552f834ceef361a8d12a0b8dad8` 0→1 500 / 500<br>sushi_v3 `0x4d1576158518dd61924218446c1057cf03138d57` 1→0 3000 / 3000 | 9.3768 | 0.7415 | 10.3340 | 10.3004 | 1.0985× | yes |
| 0x095df0c788 | 530253583 | uniswap_v3 `0x641c00a822e8b671738d32a431a4fb6074e5c79d` 0→1 500 / 500<br>other_v3_0bfb `0x7e928afb59f5de9d2f4d162f754c6eb40c88aa8e` 1→0 100 / 100<br>uniswap_v3 `0xc6962004f452be9203591991d15f6b388e09e8d0` 1→0 500 / 500 | 6.7039 | 0.4093 | 6.7034 | 6.7039 | 1.0000× | yes |
| 0x0315e2f64b | 530253988 | uniswap_v3 `0xbe3ad6a5669dc0b8b12febc03608860c31e2eef6` 0→1 100 / 100<br>uniswap_v4 `v4:0xe88bba0ec2fc9091d68344b32b504abcc59f0aa9e1ae2ef048b69bc7ec3f4df8` 1→0 500 / 500<br>uniswap_v3 `0xc473e2aee3441bf9240be85eb122abb059a3b57c` 0→1 3000 / 3000 | 6.4503 | 0.8033 | 6.2821 | 6.2014 | 0.9614× | yes |

within 30% on 6 of 7

Verdict: continue to Step 1.
