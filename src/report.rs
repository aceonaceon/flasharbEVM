//! Markdown report built from the ledger, with the go / no-go gate.

use crate::config::Config;
use anyhow::Result;
use rusqlite::Connection;
use std::fmt::Write;

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub hours: f64,
    pub blocks: i64,
    pub pools_verified: i64,
    pub pools_rejected: i64,
    pub clean: Vec<f64>,
    pub arb_total: i64,
    pub arb_same_block: i64,
    pub addressable_usd: f64,
}

impl Stats {
    pub fn per_day(&self, x: f64) -> f64 {
        if self.hours > 0.0 {
            x / self.hours * 24.0
        } else {
            0.0
        }
    }
    pub fn same_block_share(&self) -> f64 {
        if self.arb_total > 0 {
            self.arb_same_block as f64 / self.arb_total as f64
        } else {
            0.0
        }
    }
}

pub fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

fn one<T: rusqlite::types::FromSql>(c: &Connection, sql: &str) -> Result<T> {
    Ok(c.query_row(sql, [], |r| r.get(0))?)
}

pub fn collect(c: &Connection, cfg: &Config) -> Result<Stats> {
    let gas = cfg.detect.gas_cost_usd;
    let mut s = Stats {
        hours: one::<f64>(c, "SELECT COALESCE(SUM(to_ts - from_ts),0) / 3600.0 FROM coverage WHERE recording=1")?,
        blocks: one(c, "SELECT COALESCE(SUM(to_block - from_block + 1),0) FROM coverage WHERE recording=1")?,
        pools_verified: one(c, "SELECT COUNT(*) FROM pools WHERE verified=1")?,
        pools_rejected: one(c, "SELECT COUNT(*) FROM pools WHERE verified=0")?,
        arb_total: one(c, "SELECT COUNT(*) FROM opportunities WHERE suspect=0 AND close_kind='arb'")?,
        arb_same_block: one(c, "SELECT COUNT(*) FROM opportunities WHERE suspect=0 AND close_kind='arb' AND same_block=1")?,
        ..Default::default()
    };
    s.addressable_usd = c.query_row(
        "SELECT COALESCE(SUM(gross_usd - ?1),0) FROM opportunities
         WHERE suspect=0 AND close_kind='arb' AND same_block=0 AND gross_usd > ?1",
        [gas],
        |r| r.get(0),
    )?;
    let mut st = c.prepare("SELECT gross_usd FROM opportunities WHERE suspect=0 AND close_kind!='stale' ORDER BY gross_usd")?;
    s.clean = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(s)
}

#[derive(Debug, PartialEq)]
pub struct Verdict {
    pub pass: bool,
    pub reasons: Vec<String>,
}

pub fn gate(s: &Stats, cfg: &Config) -> Verdict {
    let g = &cfg.gate;
    let median = quantile(&s.clean, 0.5);
    let per_day = s.per_day(s.addressable_usd);
    let share = s.same_block_share();
    let mut reasons = Vec::new();
    let mut pass = true;
    if s.hours < 24.0 {
        pass = false;
        reasons.push(format!("數據還不到 24 小時（目前 {:.1} 小時），先不下結論", s.hours));
    }
    if per_day < g.min_addressable_usd_per_day {
        pass = false;
        reasons.push(format!(
            "扣完 gas 後，每天能撿的利潤 ${per_day:.2} < ${:.2}",
            g.min_addressable_usd_per_day
        ));
    } else {
        reasons.push(format!("扣完 gas 後，每天能撿的利潤 ${per_day:.2} ≥ ${:.2}", g.min_addressable_usd_per_day));
    }
    // Context only: they describe the competition, not whether picking up leftovers pays.
    if median < g.min_median_gross_usd {
        reasons.push(format!("參考：毛利中位數 ${median:.2}，平時的機會很小"));
    }
    if share > g.max_same_block_share {
        reasons.push(format!("參考：{:.0}% 的機會在同一個區塊就被吃掉，平時搶不贏", share * 100.0));
    }
    if pass {
        reasons.push("扣完 gas 是正的 → 可以進入合約設計（動用資金前仍需你同意）".into());
    }
    Verdict { pass, reasons }
}

fn table(c: &Connection, out: &mut String, sql: &str, header: &[&str]) -> Result<()> {
    let mut st = c.prepare(sql)?;
    let n = st.column_count();
    writeln!(out, "| {} |", header.join(" | "))?;
    writeln!(out, "|{}", "---|".repeat(header.len()))?;
    let mut rows = st.query([])?;
    let mut any = false;
    while let Some(r) = rows.next()? {
        any = true;
        let cells: Vec<String> = (0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "–".into(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                rusqlite::types::ValueRef::Real(v) => format!("{v:.2}"),
                rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                rusqlite::types::ValueRef::Blob(_) => "<blob>".into(),
            })
            .collect();
        writeln!(out, "| {} |", cells.join(" | "))?;
    }
    if !any {
        writeln!(out, "| {} |", vec!["–"; header.len()].join(" | "))?;
    }
    writeln!(out)?;
    Ok(())
}

pub fn render(c: &Connection, cfg: &Config) -> Result<String> {
    let s = collect(c, cfg)?;
    let v = gate(&s, cfg);
    let gas = cfg.detect.gas_cost_usd;
    let mut o = String::new();
    writeln!(o, "# FlashArb 側錄報表\n")?;
    writeln!(o, "## 結論：{}\n", if v.pass { "通過" } else { "未通過" })?;
    for r in &v.reasons {
        writeln!(o, "- {r}")?;
    }
    writeln!(o, "\n## 覆蓋範圍\n")?;
    writeln!(o, "- 記錄時數：{:.1} 小時，{} 個區塊", s.hours, s.blocks)?;
    writeln!(o, "- 已驗證池子：{}；被排除：{}", s.pools_verified, s.pools_rejected)?;
    writeln!(o, "\n## Tick 深度查詢（最近 24 小時，含 RPC 重試及拆批）\n")?;
    table(
        c,
        &mut o,
        "WITH RECURSIVE hours(h) AS (
           SELECT CAST(strftime('%s','now') AS INTEGER)/3600
           UNION ALL SELECT h-1 FROM hours WHERE h > CAST(strftime('%s','now') AS INTEGER)/3600-23
         ) SELECT strftime('%m-%d %H:00',h*3600,'unixepoch','+8 hours'), COALESCE(calls,0)
           FROM hours LEFT JOIN tick_rpc_hours ON hour=h ORDER BY h DESC",
        &["台灣時間", "Tick RPC 呼叫數"],
    )?;
    if cfg.chain.name.eq_ignore_ascii_case("Arbitrum") && c.prepare(
        "SELECT 1 FROM tick_rpc_hours WHERE calls>2000 AND hour>=CAST(strftime('%s','now') AS INTEGER)/3600-23"
    )?.exists([])? {
        writeln!(o, "近 24 小時有時段超過每小時 2,000 次查詢。使用 arb1 公共 RPC 時，可提高 detect.min_tick_candidate_usd。\n")?;
    }
    writeln!(o, "\n## 判斷指標（只有第二項決定結論）\n")?;
    writeln!(o, "| 指標 | 數值 | 門檻 |\n|---|---|---|")?;
    writeln!(o, "| 毛利中位數 | ${:.2} | ≥ ${:.2} |", quantile(&s.clean, 0.5), cfg.gate.min_median_gross_usd)?;
    writeln!(
        o,
        "| 每天可爭取淨利（被套利者吃掉、非同區塊，扣 gas ${gas:.2}） | ${:.2} | ≥ ${:.2} |",
        s.per_day(s.addressable_usd),
        cfg.gate.min_addressable_usd_per_day
    )?;
    writeln!(o, "| 同區塊就被吃掉的比例 | {:.0}% | ≤ {:.0}% |\n", s.same_block_share() * 100.0, cfg.gate.max_same_block_share * 100.0)?;
    writeln!(o, "## 毛利分布（排除可疑與過期）\n")?;
    writeln!(
        o,
        "- 機會數：{}（約每天 {:.0} 個）\n- 中位數 ${:.2}，p75 ${:.2}，p90 ${:.2}，最大 ${:.2}\n",
        s.clean.len(),
        s.per_day(s.clean.len() as f64),
        quantile(&s.clean, 0.5),
        quantile(&s.clean, 0.75),
        quantile(&s.clean, 0.9),
        s.clean.last().copied().unwrap_or(0.0)
    )?;
    writeln!(o, "## 機會怎麼結束的\n")?;
    table(
        c,
        &mut o,
        "SELECT CASE
            WHEN suspect=1 THEN '可疑（價差過大）'
            WHEN close_kind='stale' THEN '過期（10 分鐘沒人動）'
            WHEN close_kind='organic' THEN '一般交易抹平'
            WHEN same_block=1 THEN '套利者：同一區塊'
            WHEN delay_blocks=1 THEN '套利者：下一區塊'
            WHEN delay_blocks<=5 THEN '套利者：2–5 區塊'
            ELSE '套利者：> 5 區塊' END AS k,
          COUNT(*), SUM(gross_usd), AVG(gross_usd)
         FROM opportunities GROUP BY k ORDER BY COUNT(*) DESC",
        &["結束方式", "次數", "毛利合計 $", "平均 $"],
    )?;
    writeln!(o, "## 能撿的利潤集中在哪些時段（前 10 小時，台灣時間）\n")?;
    writeln!(o, "這個打法靠的是市場波動時剩下來的單。如果利潤集中在少數幾個小時，代表它真的是「出事才有」。\n")?;
    table(
        c,
        &mut o,
        &format!(
            "SELECT strftime('%m-%d %H:00', open_ts, 'unixepoch', '+8 hours') AS h,
               COUNT(*),
               SUM(CASE WHEN close_kind='arb' AND same_block=0 AND gross_usd>{gas} THEN gross_usd-{gas} ELSE 0 END) AS pick,
               MAX(gross_usd)
             FROM opportunities WHERE suspect=0 AND close_kind!='stale'
             GROUP BY h HAVING pick > 0 ORDER BY pick DESC LIMIT 10"
        ),
        &["時段", "機會數", "能撿的淨利 $", "最大單筆毛利 $"],
    )?;
    writeln!(o, "## 大價差事件（價差 > {:.0}%，待驗證）\n", cfg.detect.suspect_gap_pct)?;
    writeln!(o, "這些不算進上面的數字，因為可能是資料錯誤；但也可能正是「池子被打穿、對手沒搶完」的那種單，要逐筆驗證。\n")?;
    table(
        c,
        &mut o,
        "SELECT strftime('%m-%d %H:%M', open_ts, 'unixepoch', '+8 hours'), venue_a||' × '||venue_b,
           gap_pct, gross_usd, close_kind, delay_blocks, close_tx
         FROM opportunities WHERE suspect=1 ORDER BY open_ts DESC LIMIT 20",
        &["時間", "組合", "價差 %", "估計毛利 $", "結束方式", "幾個區塊後", "結束交易"],
    )?;
    writeln!(o, "## 主流幣 vs 長尾\n")?;
    table(
        c,
        &mut o,
        &format!(
            "SELECT CASE WHEN major=1 THEN '主流' ELSE '長尾' END, COUNT(*), SUM(gross_usd),
               SUM(CASE WHEN close_kind='arb' AND same_block=0 AND gross_usd>{gas} THEN gross_usd-{gas} ELSE 0 END)
             FROM opportunities WHERE suspect=0 AND close_kind!='stale' GROUP BY major"
        ),
        &["類別", "次數", "毛利合計 $", "可爭取淨利 $"],
    )?;
    writeln!(o, "## 兩池來回 vs 三角\n")?;
    writeln!(o, "三角＝三個池子繞一圈（A/B、B/C、C/A，C 是主流幣）。同一個價差常同時出現在很多條三角路線上，每個被動到的池子只記最賺的那一條。\n")?;
    table(
        c,
        &mut o,
        &format!(
            "SELECT CASE WHEN hops=3 THEN '三角' ELSE '兩池' END, COUNT(*), SUM(gross_usd),
               SUM(CASE WHEN close_kind='arb' THEN 1 ELSE 0 END),
               ROUND(100.0*SUM(CASE WHEN close_kind='arb' AND same_block=1 THEN 1 ELSE 0 END)
                 /MAX(1,SUM(CASE WHEN close_kind='arb' THEN 1 ELSE 0 END)),0),
               SUM(CASE WHEN close_kind='arb' AND same_block=0 AND gross_usd>{gas} THEN gross_usd-{gas} ELSE 0 END)
             FROM opportunities WHERE suspect=0 AND close_kind!='stale' GROUP BY hops ORDER BY hops"
        ),
        &["類型", "次數", "毛利合計 $", "被套利者吃掉", "同區塊 %", "可爭取淨利 $"],
    )?;
    writeln!(o, "## 最常出現的 DEX 組合（前 10）\n")?;
    table(
        c,
        &mut o,
        "SELECT CASE WHEN venue_c IS NOT NULL THEN venue_a||' × '||venue_b||' × '||venue_c
                WHEN venue_a<venue_b THEN venue_a||' × '||venue_b ELSE venue_b||' × '||venue_a END AS v,
           COUNT(*), SUM(gross_usd)
         FROM opportunities WHERE suspect=0 AND close_kind!='stale' GROUP BY v ORDER BY SUM(gross_usd) DESC LIMIT 10",
        &["組合", "次數", "毛利合計 $"],
    )?;
    writeln!(o, "## 對手：吃掉機會的合約（前 10）\n")?;
    writeln!(o, "集中度越高，代表越少數的專業玩家在壟斷。\n")?;
    table(
        c,
        &mut o,
        "SELECT COALESCE(closer_sender,'(v2 池，無 sender)'), COUNT(*), SUM(gross_usd),
           ROUND(100.0*COUNT(*)/(SELECT COUNT(*) FROM opportunities WHERE close_kind='arb' AND suspect=0),1)
         FROM opportunities WHERE close_kind='arb' AND suspect=0
         GROUP BY closer_sender ORDER BY COUNT(*) DESC LIMIT 10",
        &["合約", "次數", "毛利合計 $", "佔比 %"],
    )?;
    writeln!(o, "## 對手出價（抽樣）\n")?;
    writeln!(o, "priority fee 佔機會毛利的比例，就是對手的 α。我們的 α 要比它高才搶得到。\n")?;
    table(
        c,
        &mut o,
        "SELECT COUNT(*), AVG(t.priority_usd), AVG(t.total_fee_usd),
           AVG(CASE WHEN o.gross_usd>0 THEN t.priority_usd/o.gross_usd END)
         FROM closer_txs t JOIN opportunities o ON o.id=t.opp_id",
        &["樣本數", "平均 priority fee $", "平均總手續費 $", "平均 α"],
    )?;
    writeln!(o, "## 對手實際賺多少（讀收據，最近 24 小時，前 10 個合約）\n")?;
    writeln!(o, "不靠我們的價格模型：直接讀對手交易的收據，算它的合約和收款地址多拿到多少代幣。「估計每天」已按抽樣率放大（讀收據失敗的那幾筆也算在抽樣數裡，所以會略為低估）。tip 佔比越高，代表利潤越是被競價燒掉。\n")?;
    table(
        c,
        &mut o,
        "SELECT a.bot, COUNT(*), SUM(a.profit_usd), SUM(a.tip_usd), SUM(a.profit_usd-a.fee_usd),
           ROUND(100.0*SUM(a.tip_usd)/MAX(SUM(a.profit_usd),1e-9),0),
           SUM((a.profit_usd-a.fee_usd)/COALESCE(s.rate,1.0)) * 86400.0
             / MAX((SELECT MAX(ts)-MIN(ts) FROM rival_arbs WHERE ts > (SELECT MAX(ts) FROM rival_arbs)-86400), 3600)
         FROM rival_arbs a LEFT JOIN rival_sampling s ON s.hour = a.ts/3600
         WHERE a.ts > (SELECT MAX(ts) FROM rival_arbs) - 86400
         GROUP BY a.bot ORDER BY SUM(a.profit_usd-a.fee_usd) DESC LIMIT 10",
        &["合約", "抽到的套利", "毛利 $", "tip $", "淨利 $", "tip 佔毛利 %", "估計每天淨利 $"],
    )?;
    writeln!(o, "## 行情越亂，剩下的越多嗎？（台灣時間每小時，依 ETH 波動排序前 12）\n")?;
    writeln!(o, "直接檢驗「市場出狀況時才有剩單」：如果假設成立，波動大的小時應該淨利高、tip 佔比低（對手吃不完、不用搶）。\n")?;
    table(
        c,
        &mut o,
        "WITH p AS (SELECT ts/3600 AS h, 100.0*(MAX(eth_usd)-MIN(eth_usd))/AVG(eth_usd) AS vol FROM price_ticks GROUP BY h),
              r AS (SELECT a.ts/3600 AS h, COUNT(*) AS n, SUM(a.profit_usd/COALESCE(s.rate,1.0)) AS gross,
                      SUM((a.profit_usd-a.fee_usd)/COALESCE(s.rate,1.0)) AS net, SUM(a.tip_usd) AS tip, SUM(a.profit_usd) AS g
                    FROM rival_arbs a LEFT JOIN rival_sampling s ON s.hour = a.ts/3600 GROUP BY h)
         SELECT strftime('%m-%d %H:00', p.h*3600, 'unixepoch', '+8 hours'), p.vol, r.n, r.gross, r.net,
           ROUND(100.0*r.tip/MAX(r.g,1e-9),0)
         FROM p JOIN r ON r.h = p.h ORDER BY p.vol DESC LIMIT 12",
        &["時段", "ETH 高低差 %", "抽到的套利", "估計毛利 $", "估計淨利 $", "tip 佔毛利 %"],
    )?;
    writeln!(o, "## 擁擠度：別人失敗了多少次（抽樣）\n")?;
    writeln!(o, "抽樣「對手套利成交的那個區塊」，數裡面有多少合約呼叫失敗。失敗越多，代表越多機器人在同一個機會上亂槍打鳥。\n")?;
    table(
        c,
        &mut o,
        "SELECT COUNT(*), SUM(calls), SUM(reverted),
           ROUND(100.0*SUM(reverted)/MAX(SUM(calls),1),1),
           ROUND(100.0*SUM(reverted_gas)/MAX(SUM(gas),1),1)
         FROM block_stats",
        &["抽樣區塊", "合約呼叫", "失敗", "失敗比例 %", "失敗吃掉的 gas %"],
    )?;
    if cfg.detect.fail_cost_usd > 0.0 {
        writeln!(o, "這條鏈失敗一次要付約 ${:.3} 的 gas。\n", cfg.detect.fail_cost_usd)?;
    } else {
        writeln!(o, "這條鏈失敗不用付錢（條件式交易或私有打包）。\n")?;
    }
    writeln!(o, "## 沒被認得的 factory（前 5，看到大的可以補進 config.toml）\n")?;
    table(
        c,
        &mut o,
        "SELECT factory, events FROM unknown_factories ORDER BY events DESC LIMIT 5",
        &["factory", "事件數"],
    )?;
    writeln!(
        o,
        "## 已知的近似\n\n- CL 候選路徑使用已查得的 tick 深度，範圍外的成交量視為零。Algebra 與 Aero CL 只估目前區間。\n- Aero CL 只算了 swap 前的 hook 費率，swap 後的加收沒算進去。\n- Algebra（Camelot v3）的動態費率只在發現池子時讀一次。\n- 「可爭取」是理論上限：還沒扣我們自己的延遲與勝率。"
    )?;
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::{CloseKind, Opportunity};
    use crate::ledger::Ledger;
    use alloy::primitives::{Address, B256};
    use std::path::Path;

    fn cfg() -> Config {
        Config::load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/config.toml"))).unwrap()
    }

    fn opp(gross: f64, kind: CloseKind, open: u64, close: u64) -> Opportunity {
        Opportunity {
            pool_a: Address::repeat_byte(1),
            pool_b: Address::repeat_byte(2),
            pool_c: None,
            venue_a: "uniswap_v3".into(),
            venue_b: "aero_cl".into(),
            venue_c: None,
            token0: Address::repeat_byte(3),
            token1: Address::repeat_byte(4),
            token2: None,
            major: false,
            open_block: open,
            open_tx: B256::ZERO,
            depth_model: "capped",
            gross_usd: gross,
            peak_usd: gross,
            gap_pct: 1.0,
            suspect: false,
            min_depth_usd: 10_000.0,
            close_block: close,
            close_tx: Some(B256::ZERO),
            close_kind: kind,
            closer_sender: Some(Address::repeat_byte(9)),
        }
    }

    #[test]
    fn quantiles() {
        let v = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(quantile(&v, 0.0), 1.0);
        assert_eq!(quantile(&v, 1.0), 4.0);
        assert!((quantile(&v, 0.5) - 2.5).abs() < 1e-12);
        assert_eq!(quantile(&[], 0.5), 0.0);
    }

    #[test]
    fn gate_and_render() {
        let cfg = cfg();
        let l = Ledger::in_memory().unwrap();
        l.add_coverage(1, 345_600, 0, 86_400 * 2, true, 0).unwrap(); // 48h
        for i in 0..100u64 {
            l.insert_opportunity(&opp(1.0, CloseKind::Arb, i, i + 1), 0, (i * 1000) as i64).unwrap();
        }
        let s = collect(&l.conn, &cfg).unwrap();
        assert!((s.hours - 48.0).abs() < 1e-9);
        assert_eq!(s.arb_total, 100);
        // 100 * (1.00 - 0.03) over 2 days = 48.5/day
        assert!((s.per_day(s.addressable_usd) - 48.5).abs() < 1e-6);
        assert!(gate(&s, &cfg).pass);

        // All same-block: nothing is left to pick up, so the gate fails;
        // the same-block share shows up as context only.
        l.conn.execute("UPDATE opportunities SET same_block=1, delay_blocks=0", []).unwrap();
        let s = collect(&l.conn, &cfg).unwrap();
        let v = gate(&s, &cfg);
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.starts_with("參考") && r.contains("同一個區塊")));

        let hour = crate::now_secs() / 3600;
        l.bump_tick_calls(hour, 12).unwrap();
        l.bump_tick_calls(hour, 22).unwrap();
        let md = render(&l.conn, &cfg).unwrap();
        assert!(md.contains("Tick RPC 呼叫數") && md.contains("| 34 |"));
        assert!(md.contains("未通過"));
        assert!(md.contains("uniswap_v3"));
    }

    #[test]
    fn rival_sections_scale_by_sampling_rate() {
        let cfg = cfg();
        let l = Ledger::in_memory().unwrap();
        let bot: Address = "0x00000000000000000000000000000000000000b0".parse().unwrap();
        for i in 0..4u64 {
            let a = crate::rivals::RivalArb {
                tx: B256::repeat_byte(i as u8 + 1),
                block: i,
                tx_index: 1,
                from: Address::ZERO,
                to: bot,
                payout: None,
                swaps: 2,
                venues: "v3,v2".into(),
                gas_used: 100_000,
                effective_gas_price: 1,
                profit_usd: 1.0,
                fee_usd: 0.5,
                tip_usd: 0.4,
                unpriced: 0,
            };
            l.insert_rival_arb(&a, 7200 + i as i64 * 900).unwrap();
        }
        l.bump_rival_sampling(2, 40, 4, 4, 0.5).unwrap();
        l.insert_price_tick(7200, 1000.0).unwrap();
        l.insert_price_tick(7260, 1030.0).unwrap();
        let md = render(&l.conn, &cfg).unwrap();
        assert!(md.contains(&bot.to_string()), "{md}");
        // 4 arbs x $0.5 net at rate 0.5 = $4 over 2700 s -> 4 * 86400 / 3600 (span floor) = $96/day
        assert!(md.contains("| 96.00 |"), "{md}");
        assert!(md.contains("| 2.96 |"), "volatility (30/1015) missing: {md}");
    }
}
