//! 不经过引擎,直接根据文件内容判断哪些记录有效。
//!
//! 引擎找不到某一页,或者以为某个事务没有提交时,不会报错,只是少给出一些记录,`COUNT(*)` 也同样少。
//! 所以只比较记录数发现不了这种丢失,要与文件中实际存放的记录相比。
//!
//! 必须在引擎第一次打开文件之前读取:引擎一打开就会改动文件头。

use std::{
    collections::BTreeMap,
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::{
    header::valid_page_size,
    rawpage::{
        data_page, each_page_from, max_records_per_page, old_version, page_has_shadow, primary_rows, unpack,
        RECORD_HEADER_LEN,
    },
};

const PAGE_TYPE_PIP: u8 = 2;
const PAGE_TYPE_TIP: u8 = 3;
const PAGE_TYPE_POINTER: u8 = 4;
/// 文件头中的位置:`RDB$PAGES` 的第一个指针页、最后一个事务。
const HDR_PAGES: usize = 20;
const HDR_LAST: usize = 36;
/// 事务页、空闲页清单:页头和一个 4 字节的数之后就是位图。
const BITS_START: usize = 20;
/// 指针页:下一页、项数、表号的位置,以及数据页清单的起点。
const PTR_NEXT: usize = 20;
const PTR_COUNT: usize = 24;
const PTR_RELATION: usize = 26;
const PTR_START: usize = 32;
/// `RDB$PAGES` 的表号,以及一条记录解压后的长度。
const RDB_PAGES: u16 = 0;
const PAGES_LEN: usize = 18;
/// 记录头中的“已删除”标志。
const DELETED: u16 = 1;
/// 事务页中每个事务 2 位:已撤销、已提交。
const DEAD: u8 = 2;
const COMMITTED: u8 = 3;
/// 沿着旧版本最多找这么多步。正常的库中一两步就能找到已提交的版本。
const MAX_VERSIONS: u32 = 16;
/// 累积这么多条要看旧版本的记录,就停下来统一读一遍,这样占用的内存有上限(约 25 MB)。
const OLD_AT_ONCE: usize = 1 << 20;
const NO_MEMORY: &str = "内存不足";

/// 一条记录是否有效,以最新的、已提交的版本为准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Live,
    /// 没有已提交的版本。
    Pending,
    /// 已经删除,或者所在的页已经释放。
    Gone,
    /// 最新的版本没有提交,要看它的旧版本,在第几页第几行。由 [`View::resolve`] 继续找。
    Older(u32, u16),
    /// 有旧版本,却找不到。正常的库中没有这种情况,所以当作有效的记录。
    Broken,
}

impl Fate {
    /// 引擎应当能找到它。
    pub fn is_live(self) -> bool {
        matches!(self, Fate::Live | Fate::Broken)
    }
}

/// 一条还要看旧版本的记录。
#[derive(Debug, Clone, Copy)]
pub struct Older {
    pub page: u32,
    pub line: u16,
    pub relation: u16,
    /// 由调用者决定含义,用来认出是哪一条。
    pub from: u32,
}

/// 事务的状态。每个事务 2 位,从建库时算起:一亿个事务约 25 MB。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    page_size: u16,
    last: u32,
    /// 各事务页的位图,读不出来的为空。
    tips: Vec<Vec<u8>>,
}

fn long(page: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

fn word(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([page[at], page[at + 1]])
}

fn out_of_memory<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// 读第 `number` 页。超出文件末尾时返回 false。
fn read_page(f: &mut (impl Read + Seek), number: u32, page: &mut [u8]) -> io::Result<bool> {
    f.seek(SeekFrom::Start(u64::from(number) * page.len() as u64))?;
    match f.read_exact(page) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(e),
    }
}

impl View {
    /// 只读取需要的几页,不扫描整个文件。
    pub fn read(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<View> {
        if !valid_page_size(page_size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "页大小无效"));
        }
        let mut page = vec![0; page_size.into()];
        if !read_page(f, 0, &mut page)? {
            return Ok(View::blind(page_size));
        }
        let last = long(&page, HDR_LAST);
        let mut places = tip_places(f, long(&page, HDR_PAGES), page_size)?;
        let per_page = (u32::from(page_size) - BITS_START as u32) * 4;
        let mut view = View { page_size, last, tips: Vec::new() };
        let mut sequence = places.keys().next().copied();
        while let Some(s) = sequence {
            // 序号来自文件,可能是乱的,但事务编号不超过 2^31,所以序号也有上限。
            if s > i32::MAX as u32 / per_page {
                break;
            }
            let place = places[&s];
            if place != 0 && read_page(f, place, &mut page)? && page[0] == PAGE_TYPE_TIP {
                // 每个事务页都记着下一页,可以补上 `RDB$PAGES` 中缺少的。
                let next = long(&page, 16);
                if next != 0 {
                    places.entry(s + 1).or_insert(next);
                }
                let index = s as usize;
                if index >= view.tips.len() {
                    view.tips.try_reserve(index + 1 - view.tips.len()).map_err(out_of_memory)?;
                    view.tips.resize(index + 1, Vec::new());
                }
                let mut bits = Vec::new();
                bits.try_reserve_exact(page.len() - BITS_START).map_err(out_of_memory)?;
                bits.extend_from_slice(&page[BITS_START..]);
                view.tips[index] = bits;
            }
            sequence = places.range(s + 1..).next().map(|p| *p.0);
        }
        Ok(view)
    }

    /// 什么都不知道时用:一切事务都算作已提交。
    pub fn blind(page_size: u16) -> View {
        View { page_size, ..View::default() }
    }

    /// 事务的状态一个也读不出来。
    pub fn is_blind(&self) -> bool {
        self.tips.iter().all(Vec::is_empty)
    }

    /// 事务是否已提交。状态读不出来时算作已提交:宁可多报丢失,不能少报。
    ///
    /// 早于文件头中最早的未了结事务的,也可能是撤销了的:中断的大量写入会在文件中留下它的记录。
    fn committed(&self, transaction: u32) -> bool {
        if transaction == 0 {
            return true;
        }
        let per_page = (u32::from(self.page_size) - BITS_START as u32) * 4;
        let (tip, n) = (transaction / per_page, transaction % per_page);
        let Some(bits) = self.tips.get(tip as usize).filter(|t| !t.is_empty()) else { return true };
        let state = bits[n as usize / 4] >> (n % 4 * 2) & 3;
        // 文件头中是最后一个已经分配的编号。比它更大的编号,说明文件头是旧的,事务页可能也是旧的,
        // 所以“没有结束”不可信。
        state == COMMITTED || transaction > self.last && state != DEAD
    }

    /// 页中 `offset` 处的这个版本决定了什么。
    fn version(&self, page: &[u8], offset: usize) -> Fate {
        if self.committed(long(page, offset)) {
            return if word(page, offset + 10) & DELETED != 0 { Fate::Gone } else { Fate::Live };
        }
        match long(page, offset + 4) {
            0 => Fate::Pending,
            older => Fate::Older(older, word(page, offset + 8)),
        }
    }

    /// 一页上某表的候选记录号和各自是否有效,升序。`page` 必须是一整页;`released` 表示这一页已经释放。
    pub fn records_on(&self, page: &[u8], relation: u16, released: bool, mut each: impl FnMut(u64, Fate)) {
        primary_rows(page, relation, |record, offset| {
            each(record, if released { Fate::Gone } else { self.version(page, offset) });
        });
    }

    /// 沿着旧版本找到已提交的版本,逐条给出结果,清空 `olds`。
    ///
    /// 每一轮按页号的顺序读,每页只读一次。旧版本连成一圈时,轮数用完就结束。
    pub fn resolve(&self, f: &mut (impl Read + Seek), olds: &mut Vec<Older>, mut each: impl FnMut(&Older, Fate)) -> io::Result<()> {
        let mut page = vec![0; self.page_size.into()];
        for _ in 0..MAX_VERSIONS {
            if olds.is_empty() {
                return Ok(());
            }
            olds.sort_unstable_by_key(|o| o.page);
            let (mut left, mut loaded) = (0, None);
            for i in 0..olds.len() {
                let old = olds[i];
                let readable = match loaded {
                    Some((number, readable)) if number == old.page => readable,
                    _ => read_page(f, old.page, &mut page)?,
                };
                loaded = Some((old.page, readable));
                let offset = if readable { old_version(&page, old.relation, old.line) } else { None };
                match offset.map_or(Fate::Broken, |offset| self.version(&page, offset)) {
                    Fate::Older(page, line) => {
                        olds[left] = Older { page, line, ..old };
                        left += 1;
                    }
                    fate => each(&old, fate),
                }
            }
            olds.truncate(left);
        }
        olds.drain(..).for_each(|old| each(&old, Fate::Broken));
        Ok(())
    }

    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        for n in [self.page_size.into(), self.last, self.tips.len() as u32] {
            out.write_all(&n.to_le_bytes())?;
        }
        for tip in &self.tips {
            out.write_all(&(tip.len() as u32).to_le_bytes())?;
            out.write_all(tip)?;
        }
        Ok(())
    }

    /// 内存不足时,放不下的部分当作读不出来。
    pub fn read_from(from: &mut impl Read) -> io::Result<View> {
        let mut number = || {
            let mut b = [0; 4];
            from.read_exact(&mut b).map(|()| u32::from_le_bytes(b))
        };
        let (page_size, last, count) = (number()? as u16, number()?, number()?);
        let mut tips = Vec::new();
        for _ in 0..count {
            let mut len = [0; 4];
            from.read_exact(&mut len)?;
            let len = u64::from(u32::from_le_bytes(len));
            let mut tip = Vec::new();
            if tip.try_reserve_exact(len as usize).is_ok() {
                from.take(len).read_to_end(&mut tip)?;
            } else {
                io::copy(&mut from.take(len), &mut io::sink())?;
            }
            tips.push(tip);
        }
        Ok(View { page_size, last, tips })
    }
}

/// 事务页的序号 → 页号,取自 `RDB$PAGES`。`first` 是它的第一个指针页。
fn tip_places(f: &mut (impl Read + Seek), first: u32, page_size: u16) -> io::Result<BTreeMap<u32, u32>> {
    let (mut found, mut pointer) = (BTreeMap::new(), vec![0; page_size.into()]);
    let mut page = pointer.clone();
    let mut next = first;
    let mut sequence = 0;
    // 序号必须依次增加,所以指针页连成一圈时也会结束。
    while next != 0 && read_page(f, next, &mut pointer)? {
        if pointer[0] != PAGE_TYPE_POINTER || word(&pointer, PTR_RELATION) != RDB_PAGES || long(&pointer, 16) != sequence {
            break;
        }
        sequence += 1;
        next = long(&pointer, PTR_NEXT);
        for number in pointers(&pointer) {
            if !read_page(f, number, &mut page)? {
                continue;
            }
            primary_rows(&page, RDB_PAGES, |_, offset| {
                // 数据页清单、删除标志和旧版本之外,每条记录是:4 字节空值标志、页号、表号、序号、页类型。
                let Some(slot) = (0..usize::from(word(&page, 22))).map(|i| 24 + 4 * i).find(|&e| usize::from(word(&page, e)) == offset)
                else {
                    return;
                };
                let end = offset + usize::from(word(&page, slot + 2));
                let deleted = word(&page, offset + 10) & DELETED != 0;
                let data = page.get(offset + RECORD_HEADER_LEN..end).filter(|_| !deleted);
                if let Some(r) = data.and_then(|d| unpack(d, PAGES_LEN)) {
                    if word(&r, 8) == 0 && word(&r, 16) == u16::from(PAGE_TYPE_TIP) {
                        found.insert(long(&r, 12), long(&r, 4));
                    }
                }
            });
        }
    }
    Ok(found)
}

/// 指针页中的数据页页号。
fn pointers(page: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let count = usize::from(word(page, PTR_COUNT)).min((page.len() - PTR_START) / 4);
    (0..count).map(|i| long(page, PTR_START + 4 * i)).filter(|&n| n != 0)
}

/// 空闲页清单中标为空闲的页,每页一位。清单读不出来的部分不算空闲。
struct Free(Vec<u8>);

impl Free {
    fn read(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Free> {
        let pages = f.seek(SeekFrom::End(0))? / u64::from(page_size);
        let bytes = usize::from(page_size) - BITS_START;
        let (mut bits, mut page) = (Vec::new(), vec![0; page_size.into()]);
        let count = pages.div_ceil(bytes as u64 * 8) as usize;
        bits.try_reserve_exact(count * bytes).map_err(out_of_memory)?;
        for i in 0..count {
            // 第一份清单在第 1 页,之后的在它所管范围的前一页。
            let at = if i == 0 { 1 } else { i * bytes * 8 - 1 };
            let readable = read_page(f, at as u32, &mut page)? && page[0] == PAGE_TYPE_PIP;
            if !readable {
                page.fill(0);
            }
            bits.extend_from_slice(&page[BITS_START..]);
        }
        Ok(Free(bits))
    }

    fn contains(&self, page: u32) -> bool {
        self.0.get(page as usize / 8).is_some_and(|b| b >> (page % 8) & 1 == 1)
    }
}

/// 已经释放、但内容还留在文件中的页:删除表时,它的数据页原样留着。
///
/// 只有空闲页清单说它空闲,并且没有指针页指向它时才算。`Released` 在扫描整个文件之后才能使用。
pub struct Released {
    free: Free,
    /// 标为空闲,却仍有指针页指向的(表号、页号)。
    used: Vec<(u16, u32)>,
}

impl Released {
    pub fn read(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Released> {
        Ok(Released { free: Free::read(f, page_size)?, used: Vec::new() })
    }

    /// 扫描时逐页调用。
    pub fn see(&mut self, page: &[u8]) -> io::Result<()> {
        if page[0] == PAGE_TYPE_POINTER {
            let relation = word(page, PTR_RELATION);
            for number in pointers(page).filter(|&n| self.free.contains(n)) {
                self.used.try_reserve(1).map_err(out_of_memory)?;
                self.used.push((relation, number));
            }
        }
        Ok(())
    }

    /// 扫描结束。
    pub fn finish(&mut self) {
        self.used.sort_unstable();
        self.used.dedup();
    }

    pub fn contains(&self, relation: u16, page: u32) -> bool {
        self.free.contains(page) && self.used.binary_search(&(relation, page)).is_err()
    }
}

/// 每一页由哪张表的指针页指向:0 表示没有,[`SEVERAL`] 表示不止一张表,其余是表号加 1。
///
/// 每页 2 字节。已经释放的指针页不算。
struct Linked(Vec<u16>);

const SEVERAL: u16 = u16::MAX;

impl Linked {
    fn new(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Linked> {
        let pages = (f.seek(SeekFrom::End(0))? / u64::from(page_size)) as usize;
        let mut tables = Vec::new();
        tables.try_reserve_exact(pages).map_err(out_of_memory)?;
        tables.resize(pages, 0);
        Ok(Linked(tables))
    }

    fn see(&mut self, page: &[u8]) {
        let table = word(page, PTR_RELATION).saturating_add(1);
        for number in pointers(page) {
            if let Some(known) = self.0.get_mut(number as usize) {
                *known = if *known == 0 || *known == table { table } else { SEVERAL };
            }
        }
    }

    /// 有几张表时不能断定,当作有:删除表时中断,会留下指向别的表的指针页。
    fn contains(&self, relation: u16, page: u32) -> bool {
        self.0.get(page as usize).is_some_and(|&t| t == SEVERAL || t == relation.saturating_add(1))
    }
}

/// 表号 → 记录数。
type Counts = BTreeMap<u16, u64>;

/// 整个文件的清点结果,按表号。
#[derive(Debug, Default, PartialEq)]
pub struct Census {
    /// 有影子文件。此时没有清点。
    pub shadow: bool,
    /// 有效的记录数。没有损坏时与引擎看到的相同。
    pub live: Counts,
    /// 其中所在的页还在使用,却没有指针页指向它的。没有损坏时为空。
    pub unlinked: Counts,
    /// `live` 中找不到旧版本的。没有损坏时为空。
    pub broken: Counts,
    /// 没有提交的记录数。
    pub pending: Counts,
    /// 没能清点的原因。
    pub failed: Option<&'static str>,
}

/// 扫描一次文件:查看有没有影子文件,同时清点各表的记录。内存不足时只是不清点。
pub fn census(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Census> {
    let (mut shadow, mut failed) = (false, None);
    let mut counter = memory(Counter::new(f, page_size), &mut failed)?;
    if counter.as_ref().is_some_and(|c| c.view.is_blind()) {
        failed = Some("事务页都读不出来");
        counter = None;
    }
    let mut next = 0;
    loop {
        let mut full = false;
        each_page_from(f, page_size, next, |number, page| {
            next = number + 1;
            if page_has_shadow(page) {
                shadow = true;
                return Ok(false);
            }
            if let Some(c) = &mut counter {
                match memory(c.see(number, page), &mut failed)? {
                    Some(()) => full = c.olds.len() >= OLD_AT_ONCE,
                    None => counter = None,
                }
            }
            Ok(!full)
        })?;
        if shadow {
            return Ok(Census { shadow, ..Census::default() });
        }
        if !full {
            break;
        }
        if let Some(c) = &mut counter {
            c.resolve(f)?;
        }
    }
    let done = match counter {
        Some(c) => memory(c.finish(f), &mut failed)?,
        None => None,
    };
    Ok(done.unwrap_or(Census { failed, ..Census::default() }))
}

/// 内存不足不算错误,记下原因。
fn memory<T>(result: io::Result<T>, failed: &mut Option<&'static str>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
            *failed = Some(NO_MEMORY);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

struct Counter {
    view: View,
    released: Released,
    linked: Linked,
    found: Census,
    /// 还要看旧版本的记录。
    olds: Vec<Older>,
    /// 扫描到时还没有见到指针页指向它的数据页(表号、页号)。指针页通常在前,所以不多。
    doubtful: Vec<(u16, u32)>,
}

impl Counter {
    fn new(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Counter> {
        Ok(Counter {
            view: View::read(f, page_size)?,
            released: Released::read(f, page_size)?,
            linked: Linked::new(f, page_size)?,
            found: Census::default(),
            olds: Vec::new(),
            doubtful: Vec::new(),
        })
    }

    /// 扫描到第 `number` 页。只会因为内存不足而失败。
    fn see(&mut self, number: u32, page: &[u8]) -> io::Result<()> {
        self.released.see(page)?;
        if self.released.free.contains(number) {
            return Ok(());
        }
        if page[0] == PAGE_TYPE_POINTER {
            self.linked.see(page);
        }
        let Some(p) = data_page(page, number) else { return Ok(()) };
        if self.count(page, p.relation)? && !self.linked.contains(p.relation, number) {
            self.doubtful.try_reserve(1).map_err(out_of_memory)?;
            self.doubtful.push((p.relation, number));
        }
        Ok(())
    }

    /// 清点一页,返回这一页上有没有可能有效的记录。
    fn count(&mut self, page: &[u8], relation: u16) -> io::Result<bool> {
        self.olds.try_reserve(max_records_per_page(self.view.page_size) as usize).map_err(out_of_memory)?;
        let (mut live, mut pending) = (0, 0);
        let before = self.olds.len();
        let olds = &mut self.olds;
        self.view.records_on(page, relation, false, |_, fate| match fate {
            Fate::Older(page, line) => olds.push(Older { page, line, relation, from: 0 }),
            Fate::Pending => pending += 1,
            Fate::Gone => {}
            Fate::Live | Fate::Broken => live += 1,
        });
        add(&mut self.found.live, relation, live);
        add(&mut self.found.pending, relation, pending);
        Ok(live > 0 || self.olds.len() > before)
    }

    fn resolve(&mut self, f: &mut (impl Read + Seek)) -> io::Result<()> {
        let found = &mut self.found;
        self.view.resolve(f, &mut self.olds, |old, fate| {
            add(&mut found.live, old.relation, fate.is_live().into());
            add(&mut found.broken, old.relation, (fate == Fate::Broken).into());
            add(&mut found.pending, old.relation, (fate == Fate::Pending).into());
        })
    }

    /// 再读这些页,清点其中的记录。
    fn count_again(&mut self, f: &mut (impl Read + Seek), pages: &[(u16, u32)]) -> io::Result<()> {
        let mut page = vec![0; self.view.page_size.into()];
        for &(relation, number) in pages {
            if read_page(f, number, &mut page)? {
                self.count(&page, relation)?;
            }
            if self.olds.len() >= OLD_AT_ONCE {
                self.resolve(f)?;
            }
        }
        self.resolve(f)
    }

    /// 扫描结束。这时才知道哪些页没有指针页指向,哪些页标为空闲却仍在使用。正常的库中这两种都很少。
    fn finish(mut self, f: &mut (impl Read + Seek)) -> io::Result<Census> {
        self.resolve(f)?;
        self.released.finish();
        let used = std::mem::take(&mut self.released.used);
        self.count_again(f, &used)?;
        let mut unlinked = std::mem::take(&mut self.doubtful);
        unlinked.retain(|&(relation, page)| !self.linked.contains(relation, page));
        // 这些页已经清点过,这一遍只为了知道其中有多少。
        let mut found = std::mem::take(&mut self.found);
        self.count_again(f, &unlinked)?;
        found.unlinked = self.found.live;
        Ok(found)
    }
}

fn add(counts: &mut Counts, relation: u16, n: u64) {
    if n > 0 {
        *counts.entry(relation).or_default() += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rawpage::PAGE_TYPE_DATA;
    use std::io::Cursor;

    const PS: usize = 1024;
    const PER_TIP: u32 = (PS as u32 - 20) * 4;

    fn put(p: &mut [u8], at: usize, bytes: &[u8]) {
        p[at..at + bytes.len()].copy_from_slice(bytes);
    }

    struct Fake(Vec<u8>);

    impl Fake {
        /// 第 0 页文件头,1 空闲页清单,2 是 `RDB$PAGES` 的指针页,3 是它的数据页,4、5 是事务页,6 是表 128 的指针页。
        fn new(last: u32, pages: usize) -> Fake {
            let mut f = Fake(vec![0; pages * PS]);
            f.page(0)[0] = 1;
            for (at, n) in [(HDR_PAGES, 2), (HDR_LAST, last)] {
                put(f.page(0), at, &n.to_le_bytes());
            }
            f.page(1)[0] = PAGE_TYPE_PIP;
            f.pointer(2, RDB_PAGES, &[3]);
            f.data(3, RDB_PAGES, &[]);
            let row = |number: u32, sequence: u32| {
                let mut r = vec![0; PAGES_LEN];
                put(&mut r, 4, &number.to_le_bytes());
                put(&mut r, 12, &sequence.to_le_bytes());
                put(&mut r, 16, &u16::from(PAGE_TYPE_TIP).to_le_bytes());
                r.insert(0, PAGES_LEN as u8);
                r
            };
            // 只记着第一个事务页,第二个要由它的“下一页”找到。
            let content = row(4, 0);
            let p = f.page(3);
            put(p, 22, &1u16.to_le_bytes());
            put(p, 24, &500u16.to_le_bytes());
            put(p, 26, &(13 + content.len() as u16).to_le_bytes());
            put(p, 513, &content);
            for (page, next) in [(4, 5u32), (5, 0)] {
                f.page(page)[0] = PAGE_TYPE_TIP;
                put(f.page(page), 16, &next.to_le_bytes());
            }
            f
        }

        fn page(&mut self, n: usize) -> &mut [u8] {
            &mut self.0[n * PS..][..PS]
        }

        fn pointer(&mut self, n: usize, relation: u16, pages: &[u32]) {
            let p = self.page(n);
            p[0] = PAGE_TYPE_POINTER;
            put(p, PTR_COUNT, &(pages.len() as u16).to_le_bytes());
            put(p, PTR_RELATION, &relation.to_le_bytes());
            pages.iter().enumerate().for_each(|(i, n)| put(p, PTR_START + 4 * i, &n.to_le_bytes()));
        }

        /// 行:(事务, 标志)。
        fn data(&mut self, n: usize, relation: u16, rows: &[(u32, u16)]) {
            let p = self.page(n);
            p[0] = PAGE_TYPE_DATA;
            put(p, 16, &(n as u32).to_le_bytes());
            put(p, 20, &relation.to_le_bytes());
            put(p, 22, &(rows.len() as u16).to_le_bytes());
            for (i, (transaction, flags)) in rows.iter().enumerate() {
                let at = 500 + 20 * i;
                put(p, 24 + 4 * i, &(at as u16).to_le_bytes());
                put(p, 26 + 4 * i, &20u16.to_le_bytes());
                put(p, at, &transaction.to_le_bytes());
                put(p, at + 10, &flags.to_le_bytes());
            }
        }

        /// 第 `n` 页第 `row` 行的旧版本在哪里。
        fn back(&mut self, n: usize, row: usize, page: u32, line: u16) {
            let at = 500 + 20 * row;
            put(self.page(n), at + 4, &page.to_le_bytes());
            put(self.page(n), at + 8, &line.to_le_bytes());
        }

        fn state(&mut self, transaction: u32, state: u8) {
            let n = transaction % PER_TIP;
            self.page(4 + (transaction / PER_TIP) as usize)[20 + n as usize / 4] |= state << (n % 4 * 2);
        }

        fn free(&mut self, page: usize) {
            self.page(1)[20 + page / 8] |= 1 << (page % 8);
        }

        fn census(&self) -> Census {
            census(&mut Cursor::new(&self.0), PS as u16).unwrap()
        }

        /// 表 128 有效的和没有提交的记录数。
        fn counts(&self) -> (u64, u64) {
            let c = self.census();
            assert_eq!(c.failed, None);
            let get = |m: &BTreeMap<u16, u64>| m.get(&128).copied().unwrap_or(0);
            (get(&c.live), get(&c.pending))
        }
    }

    #[test]
    fn only_committed_rows_are_live() {
        let mut f = Fake::new(20, 10);
        // 3 已提交;0、1、2 是没有结束、两阶段提交未定、已撤销。
        for (transaction, state) in [(4, 2), (5, 3), (10, 3), (11, 0), (12, 1), (13, 2), (20, 3)] {
            f.state(transaction, state);
        }
        // 0 是引擎建库时用的;21 晚于文件头中的最后一个。
        f.data(8, 128, &[(0, 0), (5, 0), (10, 0), (11, 0), (12, 0), (13, 0), (20, 0), (21, 0)]);
        assert_eq!(f.counts(), (5, 3));
        // 早于最早的未了结事务的,同样要看它的状态。
        f.data(8, 128, &[(3, 0), (4, 0), (5, 0)]);
        assert_eq!(f.counts(), (1, 2));
        // 最后一个事务正好没有提交:它的状态在事务页中,不能当作文件头是旧的。
        let mut f = Fake::new(20, 10);
        f.data(8, 128, &[(20, 0)]);
        assert_eq!(f.counts(), (0, 1));
        // 已删除的和旧版本不算。
        f.state(5, 3);
        f.data(8, 128, &[(5, 0), (5, 1), (5, 2), (5, 4), (5, 16)]);
        assert_eq!(f.counts(), (1, 0));
    }

    #[test]
    fn newest_committed_version_counts() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.state(6, 3);
        // 没有提交的修改、删除,旧版本在另一页;连续两个没有提交的版本;旧版本已删除;没有旧版本。
        f.data(8, 128, &[(11, 0), (11, 1), (11, 32), (11, 0), (11, 0)]);
        f.data(9, 128, &[(5, 2), (5, 2), (12, 2 | 32), (5, 2), (6, 3)]);
        for (row, line) in [(0, 0), (1, 1), (2, 2), (3, 4)] {
            f.back(8, row, 9, line);
        }
        f.back(9, 2, 9, 3);
        assert_eq!(f.counts(), (3, 1));
        // 已提交的删除不看旧版本。
        f.data(8, 128, &[(6, 1)]);
        f.back(8, 0, 9, 0);
        assert_eq!(f.counts(), (0, 0));
    }

    #[test]
    fn transaction_pages_are_found_by_sequence() {
        let mut f = Fake::new(PER_TIP + 9, 10);
        f.state(PER_TIP + 3, 3);
        f.data(8, 128, &[(PER_TIP + 3, 0), (PER_TIP + 4, 0)]);
        assert_eq!(f.counts(), (1, 1));
        // 第二页读不出来:只要还有别的能读,其中的事务就当作已提交。
        f.page(5)[0] = 0;
        assert_eq!(f.counts(), (2, 0));
        // 一页都读不出来:做不了判断,不能把正常的库说成有丢失。
        f.page(4)[0] = 0;
        let c = f.census();
        assert!(c.failed.is_some() && c.live.is_empty() && c.pending.is_empty());
    }

    #[test]
    fn released_pages_are_ignored_unless_still_in_use() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.data(8, 128, &[(5, 0)]);
        f.data(9, 128, &[(5, 0), (5, 0)]);
        f.free(9);
        assert_eq!(f.counts(), (1, 0));
        // 别的表的指针页指向它,不算。
        f.pointer(6, 129, &[8, 9]);
        assert_eq!(f.counts(), (1, 0));
        // 两处都指向时只数一次。
        f.pointer(6, 128, &[8, 9]);
        f.pointer(7, 128, &[9]);
        assert_eq!(f.counts(), (3, 0));
        // 清单读不出来时,一律不算释放。
        f.pointer(6, 128, &[]);
        f.pointer(7, 128, &[]);
        f.page(1)[0] = 0;
        assert_eq!(f.counts(), (3, 0));
    }

    #[test]
    fn pages_without_pointers_are_told_apart() {
        let mut f = Fake::new(20, 12);
        f.state(5, 3);
        // 第 8 页在指针页之前,也算有。第 10 页只有没有提交的记录。
        f.data(6, 128, &[(5, 0)]);
        f.data(8, 128, &[(5, 0), (11, 0), (11, 1)]);
        f.data(9, 128, &[(5, 2)]);
        f.data(10, 128, &[(11, 0)]);
        f.back(8, 2, 9, 0);
        f.pointer(7, 128, &[6, 8]);
        let unlinked = |f: &Fake| f.census().unlinked.get(&128).copied().unwrap_or(0);
        assert_eq!((f.counts(), unlinked(&f)), ((3, 2), 0));
        f.pointer(7, 128, &[6]);
        assert_eq!((f.counts(), unlinked(&f)), ((3, 2), 2));
        // 只有别的表指向它。
        f.pointer(11, 129, &[8]);
        assert_eq!((f.counts(), unlinked(&f)), ((3, 2), 2));
        // 两张表都指向它:其中一个是删除表时留下的。
        f.pointer(7, 128, &[6, 8]);
        assert_eq!((f.counts(), unlinked(&f)), ((3, 2), 0));
        // 指针页自己已经释放,不算。
        f.pointer(11, 129, &[]);
        f.free(7);
        assert_eq!(unlinked(&f), 3);
    }

    /// 找不到旧版本,不能当作从来没有过这条记录。
    #[test]
    fn broken_chains_count_as_live() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        // 超出文件末尾、不是数据页、没有这一行、别的表、不是旧版本、连成一圈。
        f.data(8, 128, &[(11, 0); 6]);
        f.data(7, 129, &[(5, 2)]);
        f.data(9, 128, &[(5, 0), (11, 2), (11, 2)]);
        for (row, (page, line)) in [(99, 0), (4, 0), (9, 3), (7, 0), (9, 0), (9, 1)].into_iter().enumerate() {
            f.back(8, row, page, line);
        }
        f.back(9, 1, 9, 2);
        f.back(9, 2, 9, 1);
        let c = f.census();
        assert_eq!((c.live[&128], c.broken[&128], c.pending.get(&128)), (7, 6, None));
    }

    /// 第一次读取时说内存不足。
    struct NoMemoryOnce(Cursor<Vec<u8>>, bool);

    impl Read for NoMemoryOnce {
        fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.1) {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            self.0.read(to)
        }
    }

    impl Seek for NoMemoryOnce {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn lack_of_memory_is_told_and_shadows_are_still_found() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.data(8, 128, &[(5, 0)]);
        let count = |f: &Fake| census(&mut NoMemoryOnce(Cursor::new(f.0.clone()), true), PS as u16).unwrap();
        assert_eq!(count(&f), Census { failed: Some(NO_MEMORY), ..Census::default() });
        // `RDB$FILES` 中读不懂的记录当作影子文件。
        f.data(9, 10, &[(5, 32)]);
        assert!(count(&f).shadow);
        // 没有事务状态时,一切都当作已提交。
        assert!(View::blind(PS as u16).committed(7));
    }

    #[test]
    fn view_survives_saving() {
        let mut f = Fake::new(PER_TIP + 20, 10);
        f.state(11, 3);
        let view = View::read(&mut Cursor::new(&f.0), PS as u16).unwrap();
        assert_eq!(view.tips.len(), 2);
        let mut saved = Vec::new();
        view.write_to(&mut saved).unwrap();
        assert_eq!(View::read_from(&mut &saved[..]).unwrap(), view);
    }

    #[test]
    fn garbage_is_survived() {
        for n in [0u8, 1, 0x7f, 0xff] {
            for page_type in [1, 2, 3, 4, 5] {
                let mut bytes = vec![n; 10 * PS];
                bytes.chunks_mut(PS).for_each(|p| p[0] = page_type);
                put(&mut bytes, HDR_PAGES, &2u32.to_le_bytes());
                census(&mut Cursor::new(&bytes), PS as u16).unwrap();
            }
        }
        census(&mut Cursor::new([0u8; 100]), PS as u16).unwrap();
        assert!(census(&mut Cursor::new([0u8; 100]), 1000).is_err());
    }
}
