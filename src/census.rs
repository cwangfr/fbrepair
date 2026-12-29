//! 不经过引擎,直接根据文件内容判断哪些记录有效。
//!
//! 引擎找不到某一页,或者以为某个事务没有提交时,不会报错,只是少给出一些记录,`COUNT(*)` 也同样少。
//! 所以只比较记录数发现不了这种丢失,要与文件中实际存放的记录相比。
//!
//! 必须在引擎第一次打开文件之前读取:引擎一打开就会改动文件头。

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::{
    header::valid_page_size,
    pointer::{catalog, Directory, Missing, Names, Need, Slot, Wrong, FIRST_USER_TABLE, PAGE_TYPE_TIP, RDB_PAGES},
    rawpage::{
        each_page_from, expand, line_of, listed_page, max_records_per_page, old_version, page_has_shadow,
        primary_rows, row, rows, PageRef, BLOB, DELTA, FRAGMENT, INCOMPLETE, NOT_PRIMARY, PAGE_TYPE_DATA, RECORD_HEADER_LEN,
    },
};

/// 文件头中的事务编号:最早的未了结的、最早的还在进行的、最后一个。
///
/// 引擎不看状态,认为比第一个更早的都已提交。清理(sweep)之后它会增大,而清理时找不到的页中可能还有更早的、
/// 撤销了的记录。
pub(crate) const HDR_OLDEST: usize = 28;
const HDR_ACTIVE: usize = 32;
const HDR_LAST: usize = 36;
/// 事务页:页头和一个 4 字节的数之后就是位图。
const BITS_START: usize = 20;
/// 记录头中的“已删除”标志。
const DELETED: u16 = 1;
/// 事务页中每个事务 2 位:没有结束、已撤销、已提交。1 是两阶段提交未定。
const ACTIVE: u8 = 0;
const DEAD: u8 = 2;
const COMMITTED: u8 = 3;
/// 沿着旧版本最多找这么多步。正常的库中一两步就能找到已提交的版本。
const MAX_VERSIONS: u32 = 16;
/// 累积这么多条要看旧版本的记录,就停下来统一读一遍,这样占用的内存有上限(约 25 MB)。
const OLD_AT_ONCE: usize = 1 << 20;
const NO_MEMORY: &str = "内存不足";

/// 一个事务提交了没有。不知道的,既不能当作已提交而放进新库,也不能算作丢失。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Committed,
    Not,
    Unknown,
}

/// 一条记录是否有效,以最新的、已提交的版本为准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Live,
    /// 没有已提交的版本。
    Pending,
    /// 不知道它,或者对它的修改,有没有提交。
    Unknown,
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
    /// 这条记录所在的页正确登记在目录中,见 [`View::settled`]。
    pub listed: bool,
    /// 由调用者决定含义,用来认出是哪一条。
    pub from: u32,
}

/// 事务的状态。每个事务 2 位,从建库时算起:一亿个事务约 25 MB。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    page_size: u16,
    /// 文件头中的 [`HDR_OLDEST`]、[`HDR_ACTIVE`]、[`HDR_LAST`]。
    pub(crate) oldest: u32,
    active: u32,
    last: u32,
    /// 各事务页的位图,读不出来的为空。
    tips: Vec<Vec<u8>>,
    /// 其中哪些是旧的内容:文件头说已经结束的事务,在这一页中却没有结束。
    ///
    /// 引擎先写事务页,再增大文件头中的编号,所以没有损坏时不会这样,不管在什么时候中断。
    stale: Vec<bool>,
    /// 比 `last` 更大的编号,只有小于它的才可信:从 `last` 所在的事务页往后,一页接一页都读得出来,
    /// 而且正是前一页记着的下一页。前一页没有记着下一页时,可能只是较早的内容,别的事务页也没有提到它就行。
    ///
    /// 事务页的序号写错时,后面会又出现一页。照着那里的编号改文件头,引擎可能再也打不开。
    end: u32,
}

pub(crate) fn long(page: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

pub(crate) fn word(page: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([page[at], page[at + 1]])
}

pub(crate) fn out_of_memory<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// 读第 `number` 页。超出文件末尾时返回 false。
pub(crate) fn read_page(f: &mut (impl Read + Seek), number: u32, page: &mut [u8]) -> io::Result<bool> {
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
        let [oldest, active, last] = [HDR_OLDEST, HDR_ACTIVE, HDR_LAST].map(|at| long(&page, at));
        // 事务页的序号 → 页号。
        let tips = catalog(f, page_size, None)?.into_iter().filter(|c| c.relation == RDB_PAGES && c.kind == u16::from(PAGE_TYPE_TIP));
        let mut places: BTreeMap<u32, u32> = tips.map(|c| (c.sequence, c.page)).collect();
        let per_page = (u32::from(page_size) - BITS_START as u32) * 4;
        let mut view = View { page_size, oldest, active, last, ..View::default() };
        let mut sequence = places.keys().next().copied();
        // 读得出来的事务页:序号,在哪一页,记着的下一页。
        let mut chain: Vec<(u32, u32, u32)> = Vec::new();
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
                push(&mut chain, (s, place, next))?;
            }
            sequence = places.range(s + 1..).next().map(|p| *p.0);
        }
        // 引擎先在前一页中写好下一页,再写 `RDB$PAGES`。
        let named = |place| chain.iter().any(|&(_, _, next)| next == place);
        let first = chain.partition_point(|&(s, ..)| s < last / per_page);
        let mut before = None;
        for &(s, place, next) in &chain[first..] {
            let follows = match before {
                None => s == last / per_page,
                Some((b, n)) => s == b + 1 && (n == place || n == 0 && !named(place)),
            };
            if !follows {
                break;
            }
            view.end = (s + 1) * per_page;
            before = Some((s, next));
        }
        view.find_stale();
        Ok(view)
    }

    /// 一个事务页有多少个事务。
    fn per_page(&self) -> u32 {
        (u32::from(self.page_size) - BITS_START as u32) * 4
    }

    fn find_stale(&mut self) {
        let (per_page, end) = (self.per_page(), self.active.min(self.last));
        // 四个事务都有状态的字节可以跳过。
        let unfinished = |b: u8| (b | b >> 1) & 0x55 != 0x55;
        let stale = |(i, bits): (usize, &Vec<u8>)| {
            let first = i as u32 * per_page;
            let bytes = (0..bits.len() as u32).take_while(|n| first + n * 4 < end).filter(|&n| unfinished(bits[n as usize]));
            let mut numbers = bytes.flat_map(|n| (0..4).map(move |k| (first + n * 4 + k, bits[n as usize] >> (k * 2) & 3)));
            numbers.any(|(t, state)| t > 0 && t < end && state == ACTIVE)
        };
        self.stale = self.tips.iter().enumerate().map(stale).collect();
    }

    /// 有事务页读不出来,是旧的内容,或者不在应有的位置。
    fn is_damaged(&self) -> bool {
        let needed = (self.last / self.per_page()) as usize;
        let beyond = self.tips.len() as u32 * self.per_page() > self.end;
        self.tips.len() <= needed || beyond || self.tips.iter().any(Vec::is_empty) || self.stale.contains(&true)
    }

    /// 比文件头中最后一个更大、事务页中又有它的状态的编号。
    fn is_later(&self, transaction: u32) -> bool {
        transaction > self.last && transaction < self.end
    }

    /// 事务页中有结果的、比文件头中最后一个更大的编号中,最大的一个。没有时为 0。
    fn last_ended(&self) -> u32 {
        let pages = self.tips.iter().take((self.end / self.per_page()) as usize);
        for (i, bits) in pages.enumerate().skip((self.last / self.per_page()) as usize).rev() {
            if let Some(at) = bits.iter().rposition(|&b| b != 0) {
                let last = i as u32 * self.per_page() + at as u32 * 4 + (7 - bits[at].leading_zeros()) / 2;
                return if last > self.last { last } else { 0 };
            }
        }
        0
    }

    /// 什么都不知道时用:一切事务都无法判断。
    pub fn blind(page_size: u16) -> View {
        View { page_size, ..View::default() }
    }

    /// 事务的状态一个也读不出来。
    pub fn is_blind(&self) -> bool {
        self.tips.iter().all(Vec::is_empty)
    }

    /// 事务页中的状态。
    ///
    /// 早于文件头中最早的未了结事务的,也可能是撤销了的:中断的大量写入会在文件中留下它的记录。
    pub(crate) fn state(&self, transaction: u32) -> State {
        // 引擎建库时用的,也用于 BLOB 等。
        if transaction == 0 {
            return State::Committed;
        }
        if transaction > self.last && !self.is_later(transaction) {
            return State::Unknown;
        }
        let (tip, n) = ((transaction / self.per_page()) as usize, transaction % self.per_page());
        let Some(bits) = self.tips.get(tip).filter(|t| !t.is_empty()) else { return State::Unknown };
        match bits[n as usize / 4] >> (n % 4 * 2) & 3 {
            COMMITTED => State::Committed,
            DEAD => State::Not,
            // 文件头中是最后一个已经分配的编号。比它更大的编号,说明文件头是旧的,事务页可能也是旧的,
            // 所以“没有结束”不可信。
            _ if transaction > self.last || self.stale[tip] => State::Unknown,
            _ => State::Not,
        }
    }

    /// 引擎能找到的记录(`listed`),在增大 [`HDR_OLDEST`] 之前,撤销了的都已经清理掉,
    /// 所以留下来的、更早的都已提交,不必看状态。引擎也是这样做的。
    fn settled(&self, transaction: u32, listed: bool) -> State {
        if listed && transaction < self.oldest { State::Committed } else { self.state(transaction) }
    }

    /// 从 `below` 往前,状态连续读得出来的事务中,最早的一个不能确定已经提交的。没有时返回 `below`。
    fn first_uncommitted(&self, below: u32) -> u32 {
        let per_page = self.per_page();
        let mut first = below;
        for tip in (0..=below.saturating_sub(1) / per_page).rev() {
            let Some(bits) = self.tips.get(tip as usize).filter(|t| !t.is_empty()) else { break };
            // 从前往后找到第一个就行。四个事务都已提交时一个字节是 0xff。
            let start = tip * per_page;
            let end = below.min(start + per_page);
            let found = (0..bits.len() as u32).filter(|&i| bits[i as usize] != 0xff).flat_map(|i| (0..4).map(move |n| start + i * 4 + n));
            first = found.take_while(|&t| t < end).find(|&t| t > 0 && self.state(t) != State::Committed).unwrap_or(first);
        }
        first
    }

    /// 不管事务的状态,只看最新的版本。
    pub(crate) fn newest(page: &[u8], offset: usize) -> Fate {
        if word(page, offset + 10) & DELETED != 0 { Fate::Gone } else { Fate::Live }
    }

    /// 页中 `offset` 处的这个版本决定了什么。
    pub(crate) fn version(&self, page: &[u8], offset: usize, listed: bool) -> Fate {
        match self.settled(long(page, offset), listed) {
            State::Committed => return View::newest(page, offset),
            State::Unknown => return Fate::Unknown,
            State::Not => {}
        }
        match long(page, offset + 4) {
            0 => Fate::Pending,
            older => Fate::Older(older, word(page, offset + 8)),
        }
    }

    /// 一页上某表的候选记录号和各自是否有效,升序。`page` 必须是一整页;`released` 表示这一页已经释放,
    /// `listed` 表示它正确登记在目录中。
    pub fn records_on(&self, page: &[u8], relation: u16, released: bool, listed: bool, mut each: impl FnMut(u64, Fate)) {
        primary_rows(page, relation, |record, offset| {
            each(record, if released { Fate::Gone } else { self.version(page, offset, listed) });
        });
    }

    /// 沿着旧版本找到已提交的版本,逐条给出结果,清空 `olds`。
    ///
    /// 每一轮按页号的顺序读,每页只读一次。旧版本连成一圈时,轮数用完就结束。
    /// `each` 的最后一项是这个版本,包括记录头,没有解压。
    pub(crate) fn resolve(
        &self,
        f: &mut (impl Read + Seek),
        olds: &mut Vec<Older>,
        mut each: impl FnMut(&Older, Fate, Option<&[u8]>),
    ) -> io::Result<()> {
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
                match offset.map_or(Fate::Broken, |offset| self.version(&page, offset, old.listed)) {
                    Fate::Older(page, line) => {
                        olds[left] = Older { page, line, ..old };
                        left += 1;
                    }
                    fate => each(&old, fate, offset.and(row(&page, old.line)).map(|r| &page[r])),
                }
            }
            olds.truncate(left);
        }
        olds.drain(..).for_each(|old| each(&old, Fate::Broken, None));
        Ok(())
    }

    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        for n in [self.page_size.into(), self.oldest, self.active, self.last, self.end, self.tips.len() as u32] {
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
        let page_size = number()? as u16;
        let (oldest, active, last, end, count) = (number()?, number()?, number()?, number()?, number()?);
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
        let mut view = View { page_size, oldest, active, last, tips, stale: Vec::new(), end };
        view.find_stale();
        Ok(view)
    }
}

/// 表号 → 记录数。
type Counts = BTreeMap<u16, u64>;

/// 整个文件的清点结果,按表号。只包括用户的表。
#[derive(Debug, Default, PartialEq)]
pub struct Census {
    /// 有影子文件。此时没有清点。
    pub shadow: bool,
    /// 有效的记录数。没有损坏时与引擎看到的相同。
    pub live: Counts,
    /// 其中所在的页还在使用,却没有登记在这张表的目录中的。没有损坏时为空。
    pub unlinked: Counts,
    /// `live` 中找不到旧版本的。没有损坏时为空。
    pub broken: Counts,
    /// 引擎读这张表时多读出的记录:同一页登记了几次,或者登记的是别的表的页。没有损坏时为空。
    pub repeated: Counts,
    /// 有记录在用的 BLOB 还在文件中,它们的位置却给了别的页,再也读不到。没有损坏时为空。
    pub blobs_lost: BTreeSet<u16>,
    /// 没有提交的记录数。
    pub pending: Counts,
    /// 不知道有没有提交的记录数,包括不知道有没有提交的修改和删除。不在 `live` 中。没有损坏时为空。
    pub unknown: Counts,
    /// 事务页有损坏,是旧的内容,或者不在应有的位置。
    pub states_damaged: bool,
    /// 文件头是旧的时,最后一个事务应当是哪个。没有损坏时为 0。见 [`renew_header`]。
    pub newest: u32,
    /// 各表(包括系统表)的记录中,比改正之后的 [`HDR_LAST`] 还大的事务编号,最小的一个。没有损坏时为空。
    ///
    /// 引擎在副本中用到这个编号时,那个事务没有提交过的内容就成了已提交的。
    pub beyond: BTreeMap<u16, u32>,
    /// 空闲页清单说正在使用、却没有类型的页数:多半是清零了,其中可能有数据页。中断的写入也会留下这样的页。
    /// 不包括损坏了的指针页。
    pub blank: u64,
    /// 各表的目录,以及其中与数据页不一致的地方。
    pub directory: Directory,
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

/// 文件头是旧的时,改正副本中最后一个事务的编号。必须在引擎第一次打开它之前。
///
/// 否则引擎会把已经用过的编号再用一次:原来那个事务没有提交过的内容,会随着新的事务一起变成已提交的。
pub fn renew_header(f: &mut (impl Write + Seek), census: &Census) -> io::Result<()> {
    if census.newest > 0 {
        f.seek(SeekFrom::Start(HDR_LAST as u64))?;
        f.write_all(&census.newest.to_le_bytes())?;
        f.flush()?;
    }
    Ok(())
}

/// 引擎已经用到了哪个事务编号。
pub fn last_transaction(f: &mut (impl Read + Seek)) -> io::Result<u32> {
    let mut last = [0; 4];
    f.seek(SeekFrom::Start(HDR_LAST as u64))?;
    f.read_exact(&mut last)?;
    Ok(u32::from_le_bytes(last))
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

fn push<T>(list: &mut Vec<T>, item: T) -> io::Result<()> {
    list.try_reserve(1).map_err(out_of_memory)?;
    list.push(item);
    Ok(())
}

struct Counter {
    view: View,
    names: Names,
    /// 损坏了的指针页的位置。
    lost_places: BTreeSet<u32>,
    found: Census,
    /// 还要看旧版本的记录。
    olds: Vec<Older>,
    /// 没有登记在正确位置的数据页,其中只有没有提交的记录的除外。正常的库中很少。
    loose: Vec<PageRef>,
    /// 引擎还会从别的位置读到的数据页,不论它们自己有没有正确登记。
    elsewhere: Vec<PageRef>,
    /// 引擎能找到的记录中,有早于 [`HDR_OLDEST`]、状态却不是已提交的:事务页是旧的内容。
    /// 这时不能让引擎去看那些事务的状态,否则完好的表会少掉记录。
    doubtful: bool,
}

/// [`Older::from`] 中的标志:算作 [`Content::seen`]。
const SEEN: u32 = 1 << 31;

/// 一页上有什么。
#[derive(Clone, Copy, Default)]
struct Content {
    live: u64,
    broken: u64,
    pending: u64,
    unknown: u64,
    /// 这一页登记在目录中时引擎会读出多少条。只在它登记在别处时才数。
    seen: u64,
    blobs: bool,
    flags: u8,
    /// 见 [`Missing::undone`]。
    undone: u32,
    /// 这样的记录有多少条。
    undone_rows: u64,
}

impl Counter {
    fn new(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Counter> {
        let view = View::read(f, page_size)?;
        let (directory, names) = Directory::read(f, page_size, &view)?;
        let lost_places = directory.lost_places();
        let (states_damaged, newest) = (view.is_damaged(), view.last_ended());
        let found = Census { directory, states_damaged, newest, ..Census::default() };
        let (olds, loose, elsewhere) = (Vec::new(), Vec::new(), Vec::new());
        Ok(Counter { view, names, lost_places, found, olds, loose, elsewhere, doubtful: false })
    }

    /// 扫描到第 `number` 页。只会因为内存不足而失败。
    fn see(&mut self, number: u32, page: &[u8]) -> io::Result<()> {
        let p = listed_page(page, number);
        self.found.blank += u64::from(page[0] == 0 && !self.names.is_free(number) && !self.lost_places.contains(&number));
        // BLOB 的开头不是事务编号,是页号。
        let mut beyond = None;
        if page[0] == PAGE_TYPE_DATA {
            let numbers = rows(page).filter(|r| word(page, r.start + 10) & (BLOB | FRAGMENT) == 0).map(|r| long(page, r.start));
            for t in numbers.filter(|&t| t > self.view.last) {
                if self.view.is_later(t) {
                    self.found.newest = self.found.newest.max(t);
                } else {
                    beyond = Some(beyond.map_or(t, |b: u32| b.min(t)));
                }
            }
        }
        let (mut right, mut wrong) = (false, false);
        for slot in self.names.of(number) {
            if p.is_some_and(|p| Slot::from(p) == slot) && !right {
                right = true;
                continue;
            }
            wrong |= p.is_some();
            // 引擎只看它是不是数据页。
            push(&mut self.found.directory.wrong, Wrong { slot, page: number, misleads: page[0] == PAGE_TYPE_DATA })?;
        }
        let Some(p) = p else { return Ok(()) };
        if wrong {
            push(&mut self.elsewhere, p)?;
        }
        if self.names.released(p.relation, number) {
            return Ok(());
        }
        if let Some(t) = beyond {
            self.found.beyond.entry(p.relation).and_modify(|b| *b = t.min(*b)).or_insert(t);
        }
        if p.relation < FIRST_USER_TABLE {
            // 系统表的目录没有读,没有释放的页都算登记了。
            let versions = rows(page).filter(|r| word(page, r.start + 10) & (BLOB | FRAGMENT) == 0);
            self.doubtful |= versions.map(|r| long(page, r.start)).any(|t| t < self.view.oldest && self.view.state(t) != State::Committed);
            return Ok(());
        }
        if self.lost_places.contains(&number) {
            // 指针页的位置上多半是写错了地方的一份副本。确实登记在这里的除外。
            if !right {
                return Ok(());
            }
            self.found.directory.taken(number);
        }
        if right {
            return self.count(page, p.relation);
        }
        // 中断的大量写入会留下许多这样的页,其中的记录没有一条提交过。
        let (mut pending, mut others) = (0, false);
        for r in rows(page) {
            let primary = word(page, r.start + 10) & NOT_PRIMARY == 0;
            if primary && self.view.version(page, r.start, false) == Fate::Pending { pending += 1 } else { others = true }
        }
        if others {
            return push(&mut self.loose, p);
        }
        add(&mut self.found.pending, p.relation, pending);
        Ok(())
    }

    /// 清点正确登记的一页。
    fn count(&mut self, page: &[u8], relation: u16) -> io::Result<()> {
        self.olds.try_reserve(max_records_per_page(self.view.page_size) as usize).map_err(out_of_memory)?;
        let mut c = Content::default();
        let (olds, view) = (&mut self.olds, &self.view);
        primary_rows(page, relation, |_, offset| {
            let transaction = long(page, offset);
            self.doubtful |= transaction < view.oldest && view.state(transaction) != State::Committed;
            match view.version(page, offset, true) {
                Fate::Older(page, line) => olds.push(Older { page, line, relation, listed: true, from: 0 }),
                fate => c.add(fate),
            }
        });
        self.found.add(relation, &c);
        Ok(())
    }

    fn resolve(&mut self, f: &mut (impl Read + Seek)) -> io::Result<()> {
        let (found, view, doubtful) = (&mut self.found, &self.view, &mut self.doubtful);
        view.resolve(f, &mut self.olds, |old, fate, version| {
            let mut c = Content::default();
            c.add(fate);
            found.add(old.relation, &c);
            let transaction = version.map_or(0, |v| long(v, 0));
            *doubtful |= transaction < view.oldest && view.state(transaction) != State::Committed;
        })
    }

    /// 再读这些页,逐页看有什么。`pages` 按页号排列。
    fn look(&self, f: &mut (impl Read + Seek), pages: &[PageRef]) -> io::Result<Vec<Content>> {
        let mut found: Vec<Content> = Vec::new();
        found.try_reserve_exact(pages.len()).map_err(out_of_memory)?;
        found.resize(pages.len(), Content { undone: u32::MAX, ..Content::default() });
        let oldest = self.view.oldest;
        let (mut page, mut olds) = (vec![0; self.view.page_size.into()], Vec::new());
        for (from, p) in pages.iter().enumerate() {
            if read_page(f, p.page, &mut page)? {
                olds.try_reserve(2 * max_records_per_page(self.view.page_size) as usize).map_err(out_of_memory)?;
                let c = &mut found[from];
                c.flags = page[1];
                c.blobs = rows(&page).any(|r| word(&page, r.start + 10) & BLOB != 0);
                let listed = self.names.of(p.page).next().is_some();
                primary_rows(&page, p.relation, |_, offset| {
                    let transaction = long(&page, offset);
                    if transaction < oldest && self.view.state(transaction) == State::Not {
                        c.undone = c.undone.min(transaction);
                        c.undone_rows += 1;
                    }
                    let older = |page, line, listed, from| Older { page, line, relation: p.relation, listed, from };
                    match self.view.version(&page, offset, false) {
                        Fate::Older(page, line) => olds.push(older(page, line, false, from as u32)),
                        fate => c.add(fate),
                    }
                    if listed {
                        match self.view.version(&page, offset, true) {
                            Fate::Older(page, line) => olds.push(older(page, line, true, from as u32 | SEEN)),
                            fate => c.seen += u64::from(fate.is_live()),
                        }
                    }
                });
            }
            if olds.len() >= OLD_AT_ONCE || from + 1 == pages.len() {
                self.view.resolve(f, &mut olds, |old, fate, _| {
                    let c = &mut found[(old.from & !SEEN) as usize];
                    if old.from & SEEN == 0 { c.add(fate) } else { c.seen += u64::from(fate.is_live()) }
                })?;
            }
        }
        Ok(found)
    }

    /// 扫描结束。没有正确登记的数据页中,哪些应当登记;引擎多读出了多少。正常的库中几乎没有这样的页。
    fn finish(mut self, f: &mut (impl Read + Seek)) -> io::Result<Census> {
        self.resolve(f)?;
        self.found.directory.wrong.sort_unstable();
        let mut loose = std::mem::take(&mut self.loose);
        loose.sort_unstable();
        let mut last = (0, Vec::new());
        // 那个位置已经登记了正确的一页:这一页可能是它的副本,写错了地方。内容不同时,是引擎以为位置空着,
        // 给了新的一页,这一页的记录就再也找不到了。
        let (mut left, mut replaced) = (Vec::new(), Vec::new());
        let (mut one, mut other) = (vec![0; self.view.page_size.into()], vec![0; self.view.page_size.into()]);
        for p in loose {
            let entry = self.found.directory.entry(f, p.into(), &mut last)?;
            if entry == 0 || self.found.directory.is_wrong(p.into()) {
                push(&mut left, p)?;
            } else if !read_page(f, p.page, &mut one)? || !read_page(f, entry, &mut other)? || one[16..] != other[16..] {
                push(&mut replaced, p)?;
            }
        }
        let mut pages = std::mem::take(&mut self.elsewhere);
        pages.try_reserve(left.len() + replaced.len()).map_err(out_of_memory)?;
        pages.extend(left.iter().chain(&replaced));
        pages.sort_unstable_by_key(|p| p.page);
        pages.dedup();
        let contents = self.look(f, &pages)?;
        let content = |p: &PageRef| contents[pages.binary_search_by_key(&p.page, |p| p.page).expect("已经看过这一页")];

        // 引擎把早于 `oldest` 的都当作已提交。补上的页中有这样的、撤销了的记录时,要让引擎去看它们的状态。
        if contents.iter().any(|c| c.undone < u32::MAX) && !self.doubtful {
            self.found.directory.oldest_needed = self.view.first_uncommitted(self.view.oldest);
        }
        let needed = self.found.directory.oldest_needed;
        // 这些页不能补上:其中有不知道有没有提交的记录,或者会带来没有提交的记录。
        let blocked = |p: &PageRef| content(p).unknown > 0 || content(p).undone < needed;

        let same = |a: &PageRef, b: &PageRef| Slot::from(*a) == Slot::from(*b);
        // 内容完全相同的几页只留一页。
        let mut distinct: Vec<PageRef> = Vec::new();
        distinct.try_reserve_exact(left.len()).map_err(out_of_memory)?;
        for group in left.chunk_by(same) {
            let from = distinct.len();
            for p in group {
                let mut copy = false;
                if group.len() > 1 && read_page(f, p.page, &mut one)? {
                    for q in &distinct[from..] {
                        copy |= read_page(f, q.page, &mut other)? && one[16..] == other[16..];
                    }
                }
                if !copy {
                    distinct.push(*p);
                }
            }
        }
        let left = distinct;
        // 只有 BLOB 的页:目录完好时,中断的写入也会留下它们。有几页在同一位置时,也要看哪一页有用。
        // 不能补上的页中有在用的 BLOB 时,要说明。
        let (mut asked, mut with_rows) = (Vec::new(), Vec::new());
        for group in left.chunk_by(same) {
            let unsure = self.found.directory.readable(group[0].into()) || group.len() > 1;
            for p in group.iter().filter(|p| content(p).blobs && (unsure && content(p).live == 0 || blocked(p))) {
                push(&mut asked, *p)?;
            }
            if group.len() > 1 {
                for p in group.iter().filter(|p| content(p).live > 0) {
                    push(&mut with_rows, *p)?;
                }
            }
        }
        for p in replaced.iter().filter(|p| content(p).blobs) {
            push(&mut asked, *p)?;
        }
        asked.sort_unstable();
        let used = self.blobs_in_use(f, &asked, &with_rows)?;
        let in_use = |p: &PageRef| asked.binary_search(p).is_ok_and(|i| used[i]);
        let need = |p: &PageRef| match content(p) {
            c if c.live > 0 => Need::Rows,
            _ if in_use(p) => Need::Blobs,
            c if c.blobs && asked.binary_search(p).is_err() => Need::Perhaps,
            _ => Need::Nothing,
        };

        let found = &mut self.found;
        for group in left.chunk_by(same) {
            let best = group.iter().map(need).max().expect("至少有一页");
            let first = group.iter().find(|p| need(p) == best).expect("至少有一页");
            let several = group.iter().filter(|p| need(p) > Need::Perhaps).count() > 1;
            // 有几页时只有一页是真的,所以数目按最少的算。
            let c = group.iter().filter(|p| need(p) == best).map(content).min_by_key(|c| c.live).expect("至少有一页");
            add(&mut found.live, first.relation, c.live);
            add(&mut found.broken, first.relation, c.broken);
            for p in group {
                let c = content(p);
                // 撤销了的记录不在补上的页中时,与平常一样。
                let doubted = if c.undone < needed { c.undone_rows.min(c.pending) } else { 0 };
                add(&mut found.pending, p.relation, c.pending - doubted);
                add(&mut found.unknown, p.relation, c.unknown + doubted);
                if in_use(p) && (several || blocked(p)) {
                    found.blobs_lost.insert(p.relation);
                }
            }
            if !group.iter().any(|p| self.names.of(p.page).any(|s| s.relation == p.relation)) {
                add(&mut found.unlinked, first.relation, c.live);
            }
            if several {
                found.directory.rivals.insert((*first).into());
            } else {
                let m = Missing { at: *first, flags: content(first).flags, need: best, undone: content(first).undone, blocked: blocked(first) };
                push(&mut found.directory.missing, m)?;
            }
        }
        for p in &replaced {
            let c = content(p);
            found.add(p.relation, &c);
            if !self.names.of(p.page).any(|s| s.relation == p.relation) {
                add(&mut found.unlinked, p.relation, c.live);
            }
            if in_use(p) {
                found.blobs_lost.insert(p.relation);
            }
        }
        // 每一处登记,引擎都会读一遍。其中有一遍是应当读的:这一页的记录算在 `live` 中。
        for p in &pages {
            let counted = found.directory.missing.binary_search_by_key(p, |m| m.at).is_ok() || replaced.binary_search(p).is_ok();
            let right = self.names.of(p.page).any(|s| s == Slot::from(*p));
            let mut due = right || counted;
            for slot in self.names.of(p.page) {
                if due && slot.relation == p.relation {
                    due = false;
                    continue;
                }
                add(&mut found.repeated, slot.relation, content(p).seen);
            }
        }
        Ok(self.found)
    }

    /// 这些页上的 BLOB 有没有记录在用。`pages` 按 `(表号, 序号)` 排列。
    ///
    /// 同一位置登记的一页,或者 `with_rows` 中的另一页,也有这个 BLOB 时不算:记录用的是那一个,这里的是中断的写入留下的。
    ///
    /// 记录中存着 BLOB 的标识,就是它的表号和记录号,位置是 4 的倍数。要再扫描一遍文件,所以只在有这种页时才看。
    fn blobs_in_use(&self, f: &mut (impl Read + Seek), pages: &[PageRef], with_rows: &[PageRef]) -> io::Result<Vec<bool>> {
        let mut used = vec![false; pages.len()];
        let page_size = self.view.page_size;
        let tables: BTreeSet<u16> = pages.iter().map(|p| p.relation).collect();
        let mut next = if pages.is_empty() { u32::MAX } else { 0 };
        let mut buffer = Vec::new();
        while next != u32::MAX && !used.iter().all(|&u| u) {
            // 内容不在一处、或者最新的版本没有提交的记录,以及找到的标识(第几页、第几行),都等这一段读完再看。
            let (mut later, mut hits): (Vec<(u32, u16, bool)>, Vec<(usize, u16)>) = (Vec::new(), Vec::new());
            let from = std::mem::replace(&mut next, u32::MAX);
            each_page_from(f, page_size, from, |number, page| {
                let Some(p) = listed_page(page, number).filter(|p| tables.contains(&p.relation)) else {
                    return Ok(true);
                };
                if self.names.released(p.relation, number) {
                    return Ok(true);
                }
                later.try_reserve(max_records_per_page(page_size) as usize).map_err(out_of_memory)?;
                let listed = self.names.of(number).any(|s| s == p.into());
                primary_rows(page, p.relation, |record, offset| {
                    let line = line_of(record, page_size);
                    match self.view.version(page, offset, listed) {
                        Fate::Live if word(page, offset + 10) & INCOMPLETE == 0 => {
                            buffer.clear();
                            row(page, line).into_iter().for_each(|r| expand(&page[r][RECORD_HEADER_LEN..], &mut buffer));
                            self.blob_ids(&buffer, pages, &used, &mut hits);
                        }
                        Fate::Live | Fate::Older(..) => later.push((number, line, listed)),
                        _ => {}
                    }
                });
                if later.len() + hits.len() >= OLD_AT_ONCE / 8 {
                    next = number + 1;
                    return Ok(false);
                }
                Ok(true)
            })?;
            for (page, line, listed) in later {
                if let Some(record) = self.committed_content(f, page, line, listed)? {
                    self.blob_ids(&record, pages, &used, &mut hits);
                }
            }
            hits.sort_unstable();
            hits.dedup();
            let (mut page, mut last) = (vec![0; page_size.into()], (0, Vec::new()));
            for (i, line) in hits {
                let mut is_blob = |f: &mut _, number| -> io::Result<bool> {
                    Ok(read_page(f, number, &mut page)? && row(&page, line).is_some_and(|r| word(&page, r.start + 10) & BLOB != 0))
                };
                // 也可能只是碰巧相同的数,那里要真的有一个 BLOB。
                if used[i] || !is_blob(f, pages[i].page)? {
                    continue;
                }
                let slot: Slot = pages[i].into();
                let entry = self.found.directory.entry(f, slot, &mut last)?;
                let listed = entry != 0 && !self.found.directory.is_wrong(slot);
                let mut elsewhere = listed && is_blob(f, entry)?;
                let first = with_rows.partition_point(|p| Slot::from(*p) < slot);
                for p in with_rows[first..].iter().take_while(|p| Slot::from(**p) == slot).filter(|p| **p != pages[i]) {
                    elsewhere |= is_blob(f, p.page)?;
                }
                used[i] = !elsewhere;
            }
        }
        Ok(used)
    }

    /// 一条记录中有哪些标识指向 `pages`。
    fn blob_ids(&self, record: &[u8], pages: &[PageRef], used: &[bool], hits: &mut Vec<(usize, u16)>) {
        let per_page = max_records_per_page(self.view.page_size);
        for id in record.chunks_exact(4).zip(record.chunks_exact(4).skip(1)).filter(|(a, _)| a[2] == 0 && word(a, 0) >= FIRST_USER_TABLE) {
            let (relation, number) = (word(id.0, 0), u64::from(id.0[3]) << 32 | u64::from(long(id.1, 0)));
            let slot = Slot { relation, sequence: (number / per_page) as u32 };
            let first = pages.partition_point(|p| Slot::from(*p) < slot);
            for i in (first..pages.len()).take_while(|&i| Slot::from(pages[i]) == slot).filter(|&i| !used[i]) {
                hits.push((i, (number % per_page) as u16));
            }
        }
    }

    /// 一条记录最新的、已提交的版本的全部内容。找不到时返回 None。
    fn committed_content(&self, f: &mut (impl Read + Seek), mut page: u32, mut line: u16, listed: bool) -> io::Result<Option<Vec<u8>>> {
        let mut buffer = vec![0; self.view.page_size.into()];
        let mut newer: Option<Vec<u8>> = None;
        let mut delta = false;
        for _ in 0..MAX_VERSIONS {
            let Some((head, content)) = whole_record(f, page, line, &mut buffer)? else { return Ok(None) };
            // 旧版本可能只记着与新版本不同的地方。
            let record = match newer {
                Some(newer) if delta => apply_changes(newer, &content),
                _ => content,
            };
            match self.view.settled(long(&head, 0), listed) {
                State::Committed => return Ok((word(&head, 10) & DELETED == 0).then_some(record)),
                State::Unknown => break,
                State::Not => {}
            }
            (page, line, delta) = (long(&head, 4), word(&head, 8), word(&head, 10) & DELTA != 0);
            newer = Some(record);
            if page == 0 {
                break;
            }
        }
        Ok(None)
    }
}

impl Content {
    fn add(&mut self, fate: Fate) {
        self.live += u64::from(fate.is_live());
        self.broken += u64::from(fate == Fate::Broken);
        self.pending += u64::from(fate == Fate::Pending);
        self.unknown += u64::from(fate == Fate::Unknown);
    }
}

impl Census {
    fn add(&mut self, relation: u16, c: &Content) {
        add(&mut self.live, relation, c.live);
        add(&mut self.broken, relation, c.broken);
        add(&mut self.pending, relation, c.pending);
        add(&mut self.unknown, relation, c.unknown);
    }
}

/// 很长的记录分成多段时,记录头之后是下一段的页号和行号,然后才是内容。
const NEXT_PART: usize = 16;
const PART_HEADER_LEN: usize = 22;
/// 一条记录最长 64 KB。
const MAX_RECORD: usize = 1 << 16;

/// 一条记录的记录头,以及各段连在一起、解压后的内容。
fn whole_record(f: &mut (impl Read + Seek), mut page: u32, mut line: u16, buffer: &mut [u8]) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let (mut head, mut content) = (None, Vec::new());
    // 每段至少有一个字节,各段连成一圈时也会结束。
    for _ in 0..MAX_RECORD {
        let range = if read_page(f, page, buffer)? { row(buffer, line) } else { None };
        let Some(part) = range.map(|r| &buffer[r]) else { return Ok(None) };
        head.get_or_insert_with(|| part[..RECORD_HEADER_LEN].to_vec());
        let more = word(part, 10) & INCOMPLETE != 0;
        let before = content.len();
        expand(part.get(if more { PART_HEADER_LEN } else { RECORD_HEADER_LEN }..).unwrap_or(&[]), &mut content);
        if !more || content.len() > MAX_RECORD || content.len() == before {
            break;
        }
        (page, line) = (long(part, NEXT_PART), word(part, NEXT_PART + 4));
    }
    Ok(head.map(|head| (head, content)))
}

/// 由新版本得到旧版本:正数 n 之后是 n 个不同的字节,负数 -n 表示有 n 个字节相同。
fn apply_changes(mut record: Vec<u8>, mut changes: &[u8]) -> Vec<u8> {
    let mut at = 0;
    while let [control, rest @ ..] = changes {
        let n = usize::from((*control as i8).unsigned_abs());
        changes = rest;
        if (*control as i8) > 0 {
            let n = n.min(rest.len()).min(record.len() - at);
            record[at..at + n].copy_from_slice(&rest[..n]);
            changes = &rest[n..];
        }
        at = (at + n).min(record.len());
    }
    record
}

fn add(counts: &mut Counts, relation: u16, n: u64) {
    if n > 0 {
        *counts.entry(relation).or_default() += n;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pointer::{COUNT, HDR_PAGES, PAGES_LEN, PAGE_TYPE_PIP, PAGE_TYPE_POINTER, RELATION, START};
    use std::io::Cursor;

    pub(crate) const PS: usize = 1024;
    const PER_TIP: u32 = (PS as u32 - 20) * 4;

    pub(crate) fn put(p: &mut [u8], at: usize, bytes: &[u8]) {
        p[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// 最后一项是 `RDB$PAGES` 的内容:页号 → 表号、页类型、序号。
    #[derive(Clone)]
    pub(crate) struct Fake(pub Vec<u8>, BTreeMap<u32, (u16, u8, u32)>);

    impl Fake {
        /// 第 0 页文件头,1 空闲页清单,2 是 `RDB$PAGES` 的指针页,3 是它的数据页,4、5 是事务页。
        pub fn new(last: u32, pages: usize) -> Fake {
            let mut f = Fake(vec![0; pages * PS], BTreeMap::new());
            f.page(0)[0] = 1;
            for (at, n) in [(HDR_PAGES, 2), (HDR_LAST, last)] {
                put(f.page(0), at, &n.to_le_bytes());
            }
            f.page(1)[0] = PAGE_TYPE_PIP;
            f.pointer(2, RDB_PAGES, &[3]);
            // 只记着第一个事务页,第二个要由它的“下一页”找到。
            f.claim(4, RDB_PAGES, PAGE_TYPE_TIP, 0);
            for (page, next) in [(4, 5u32), (5, 0)] {
                f.page(page)[0] = PAGE_TYPE_TIP;
                put(f.page(page), 16, &next.to_le_bytes());
            }
            f
        }

        /// 在 `RDB$PAGES` 中记下第 `page` 页的用途。
        pub fn claim(&mut self, page: u32, relation: u16, kind: u8, sequence: u32) {
            self.1.insert(page, (relation, kind, sequence));
            self.write_claims();
        }

        pub fn forget(&mut self, page: u32) {
            self.1.remove(&page);
            self.write_claims();
        }

        fn write_claims(&mut self) {
            let claims = self.1.clone();
            self.data(3, RDB_PAGES, &vec![(0, 0); claims.len()]);
            for (i, (page, (relation, kind, sequence))) in claims.into_iter().enumerate() {
                let mut r = vec![PAGES_LEN as u8, 0, 0, 0, 0];
                r.extend(page.to_le_bytes());
                r.extend(relation.to_le_bytes());
                r.extend([0; 2]);
                r.extend(sequence.to_le_bytes());
                r.extend(u16::from(kind).to_le_bytes());
                let at = 300 + 40 * i;
                let p = self.page(3);
                p[at..at + 13].fill(0);
                put(p, 24 + 4 * i, &(at as u16).to_le_bytes());
                put(p, 26 + 4 * i, &(13 + r.len() as u16).to_le_bytes());
                put(p, at + 13, &r);
            }
        }

        pub fn page(&mut self, n: usize) -> &mut [u8] {
            &mut self.0[n * PS..][..PS]
        }

        /// 表的第一个指针页。`data` 写的页的序号就是页号,所以登记在同样编号的项中。
        pub fn pointer(&mut self, n: usize, relation: u16, pages: &[u32]) {
            let list: Vec<_> = pages.iter().map(|&p| (if relation == RDB_PAGES { 0 } else { p }, p)).collect();
            self.pointer_at(n, relation, 0, 0, &list);
        }

        /// 表的第 `sequence` 个指针页。`list`:在这一页中的第几项、页号。
        pub fn pointer_at(&mut self, n: usize, relation: u16, sequence: u32, next: u32, list: &[(u32, u32)]) {
            let p = self.page(n);
            p.fill(0);
            (p[0], p[1]) = (PAGE_TYPE_POINTER, u8::from(next == 0));
            put(p, 2, &12345u16.to_le_bytes());
            put(p, 16, &sequence.to_le_bytes());
            put(p, 20, &next.to_le_bytes());
            put(p, COUNT, &(list.iter().map(|e| e.0 + 1).max().unwrap_or(0) as u16).to_le_bytes());
            put(p, RELATION, &relation.to_le_bytes());
            list.iter().for_each(|(i, n)| put(p, START + 4 * *i as usize, &n.to_le_bytes()));
            if relation != RDB_PAGES {
                self.claim(n as u32, relation, PAGE_TYPE_POINTER, sequence);
            }
        }

        /// 行:(事务, 标志)。
        pub fn data(&mut self, n: usize, relation: u16, rows: &[(u32, u16)]) {
            self.data_at(n, relation, n as u32, rows);
        }

        pub fn data_at(&mut self, n: usize, relation: u16, sequence: u32, rows: &[(u32, u16)]) {
            let p = self.page(n);
            p[0] = PAGE_TYPE_DATA;
            put(p, 16, &sequence.to_le_bytes());
            put(p, 20, &relation.to_le_bytes());
            put(p, 22, &(rows.len() as u16).to_le_bytes());
            for (i, (transaction, flags)) in rows.iter().enumerate().take(20) {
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

        pub fn state(&mut self, transaction: u32, state: u8) {
            let n = transaction % PER_TIP;
            self.page(4 + (transaction / PER_TIP) as usize)[20 + n as usize / 4] |= state << (n % 4 * 2);
        }

        pub fn free(&mut self, page: usize) {
            self.page(1)[20 + page / 8] |= 1 << (page % 8);
        }

        pub fn census(&self) -> Census {
            census(&mut Cursor::new(&self.0), PS as u16).unwrap()
        }

        /// 文件头中最早的未了结的、最早的还在进行的事务。
        pub fn header(&mut self, oldest: u32, active: u32) {
            put(self.page(0), HDR_OLDEST, &oldest.to_le_bytes());
            put(self.page(0), HDR_ACTIVE, &active.to_le_bytes());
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
        // 0 是引擎建库时用的。
        f.data(8, 128, &[(0, 0), (5, 0), (10, 0), (11, 0), (12, 0), (13, 0), (20, 0)]);
        assert_eq!((f.counts(), f.census().unknown), ((4, 3), Counts::new()));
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
        assert!(!f.census().states_damaged);
        // 第二页读不出来:其中的事务有没有提交,无法判断。
        f.page(5)[0] = 0;
        assert_eq!((f.counts(), f.census().unknown), ((0, 0), [(128, 2)].into()));
        assert!(f.census().states_damaged);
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
        // 引擎把第 8 页的 2 条也算在表 129 中。
        assert_eq!(f.census().repeated, [(129, 2)].into());
        // 删除表时,`RDB$PAGES` 中不再有它的指针页。
        f.pointer(11, 129, &[]);
        f.forget(7);
        assert_eq!(unlinked(&f), 3);
    }

    /// 文件头说事务都结束了,事务页中却没有:这一页是旧的内容。其中没有结束的都无法判断,有结果的仍然可信。
    #[test]
    fn unfinished_entries_of_an_old_page_are_not_believed() {
        let mut f = Fake::new(20, 10);
        for (transaction, state) in [(1, 3), (2, 3), (3, 3), (4, 2), (5, 3)] {
            f.state(transaction, state);
        }
        f.data(8, 128, &[(4, 0), (5, 0), (6, 0), (15, 0)]);
        f.header(0, 6);
        assert_eq!((f.counts(), f.census().unknown, f.census().states_damaged), ((1, 3), Counts::new(), false));
        f.header(0, 9);
        assert_eq!((f.counts(), f.census().unknown, f.census().states_damaged), ((1, 1), [(128, 2)].into(), true));
    }

    /// 引擎能找到的记录,早于文件头中某个编号时不看状态。引擎找不到的不能这样判断。
    #[test]
    fn listed_rows_older_than_the_header_says_are_live() {
        let mut f = Fake::new(20, 10);
        f.state(15, 3);
        f.data(8, 128, &[(5, 0), (15, 0), (16, 0)]);
        // 第一个事务页读不出来,还有第二个。
        f.claim(5, RDB_PAGES, PAGE_TYPE_TIP, 1);
        f.page(4)[0] = 0;
        f.header(10, 10);
        f.pointer(7, 128, &[8]);
        let counts = |f: &Fake| { let c = f.census(); (c.live.get(&128).copied().unwrap_or(0), c.unknown.get(&128).copied().unwrap_or(0)) };
        assert_eq!(counts(&f), (1, 2));
        f.pointer(7, 128, &[]);
        assert_eq!(counts(&f), (0, 3));
    }

    /// 修改、删除有没有提交无法判断时,这条记录也算无法判断。
    #[test]
    fn unknown_changes_are_unknown() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.data(8, 128, &[(21, 0), (21, 1), (11, 0), (5, 0)]);
        f.data(9, 128, &[(5, 2), (5, 2), (21, 2)]);
        (0..3).for_each(|n| f.back(8, n, 9, n as u16));
        assert_eq!((f.counts(), f.census().unknown), ((1, 0), [(128, 3)].into()));
    }

    /// 编号比文件头中最后一个更大的事务,说明文件头是旧的。
    #[test]
    fn an_old_header_is_noticed_and_renewed() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.data(8, 128, &[(20, 0), (5, 0)]);
        assert_eq!(f.census().newest, 0);
        let mut copy = Cursor::new(f.0.clone());
        renew_header(&mut copy, &f.census()).unwrap();
        assert!(copy.into_inner() == f.0);
        // 只在事务页中;在记录中,包括旧版本和系统表;事务页范围之外的是乱码。
        f.state(27, 3);
        assert_eq!(f.census().newest, 27);
        f.data(8, 128, &[(31, 0), (5, 0), (PER_TIP * 2, 0)]);
        assert_eq!(f.census().newest, 31);
        f.data(9, 6, &[(40, 2)]);
        assert_eq!(f.census().newest, 40);
        assert_eq!((f.counts(), f.census().unknown), ((1, 0), [(128, 2)].into()));
        let mut copy = Cursor::new(f.0.clone());
        renew_header(&mut copy, &f.census()).unwrap();
        f.0 = copy.into_inner();
        assert_eq!((long(f.page(0), HDR_LAST), f.census().newest), (40, 0));
    }

    /// 从文件头中最后的编号所在的事务页往后,要一页接一页都读得出来,其中的编号才可信。后面的一律无法判断。
    #[test]
    fn numbers_behind_a_gap_are_unknown() {
        let mut f = Fake::new(20, 12);
        for transaction in [5, PER_TIP + 7] {
            f.state(transaction, 3);
        }
        f.data(8, 128, &[(5, 0), (PER_TIP + 7, 0), (PER_TIP + 9, 0)]);
        // 紧接着的一页可信。
        assert_eq!((f.census().newest, f.counts(), f.census().unknown), (PER_TIP + 9, (2, 0), [(128, 1)].into()));
        // 第一页是较早的内容,那时后面还没有:第二页没有别的页提到,仍然可信。
        put(f.page(4), 16, &0u32.to_le_bytes());
        f.claim(5, RDB_PAGES, PAGE_TYPE_TIP, 1);
        assert_eq!((f.census().newest, f.counts()), (PER_TIP + 9, (2, 0)));
        let unknown = |f: &Fake| {
            assert_eq!((f.census().newest, f.counts(), f.census().unknown), (0, (1, 0), [(128, 2)].into()));
            assert!(f.census().states_damaged);
        };
        // 第一页说后面是另一页。
        let mut g = f.clone();
        put(g.page(4), 16, &9u32.to_le_bytes());
        unknown(&g);
        // 第二页其实在另一页之后。
        let mut g = f.clone();
        g.page(9)[0] = PAGE_TYPE_TIP;
        put(g.page(9), 16, &5u32.to_le_bytes());
        g.claim(9, RDB_PAGES, PAGE_TYPE_TIP, 4);
        unknown(&g);
        // 第二页的序号错了,后面隔了几页。
        let mut g = f.clone();
        g.claim(5, RDB_PAGES, PAGE_TYPE_TIP, 3);
        g.data(8, 128, &[(5, 0), (3 * PER_TIP + 7, 0), (3 * PER_TIP + 9, 0)]);
        unknown(&g);
        // 最后的编号自己所在的一页读不出来。
        put(f.page(4), 16, &5u32.to_le_bytes());
        f.claim(5, RDB_PAGES, PAGE_TYPE_TIP, 1);
        f.page(4)[0] = 0;
        assert_eq!((f.census().newest, f.census().unknown), (0, [(128, 3)].into()));
    }

    /// BLOB 的开头是它的第一页的页号,不是事务编号。
    #[test]
    fn page_numbers_of_blobs_are_not_transactions() {
        let mut f = Fake::new(20, 10);
        f.state(5, 3);
        f.data(8, 128, &[(5, 0), (2000, BLOB), (PER_TIP * 5, BLOB)]);
        let c = f.census();
        assert_eq!((c.newest, c.states_damaged, c.unknown, c.beyond), (0, false, Counts::new(), BTreeMap::new()));
    }

    /// 各表中无法判断、引擎却可能再次用到的编号,最小的一个。
    #[test]
    fn numbers_the_engine_may_use_again_are_kept() {
        let mut f = Fake::new(20, 12);
        f.state(5, 3);
        f.page(5)[0] = 0;
        // 旧版本和系统表中的也算;已释放的页不算;可信的编号由文件头改正,不会再用。
        f.data(8, 128, &[(5, 0), (30, 0), (PER_TIP + 9, 0), (PER_TIP + 7, 2)]);
        f.data(9, 6, &[(PER_TIP + 3, 0)]);
        f.data(10, 129, &[(PER_TIP + 1, 0)]);
        f.free(10);
        let c = f.census();
        assert_eq!((c.newest, &c.beyond), (30, &[(6, PER_TIP + 3), (128, PER_TIP + 7)].into()));
        for (last, expected) in [(PER_TIP + 2, false), (PER_TIP + 3, true)] {
            put(f.page(0), HDR_LAST, &last.to_le_bytes());
            assert_eq!(last_transaction(&mut Cursor::new(&f.0)).unwrap(), last);
            assert_eq!(c.beyond.values().any(|&n| last >= n), expected);
        }
    }

    /// 清零了的页。指针页的位置是知道的,那里不会是数据页。
    #[test]
    fn blank_pages_in_use_are_counted() {
        let mut f = Fake::new(20, 14);
        f.state(5, 3);
        f.data(8, 128, &[(5, 0)]);
        let blank = f.census().blank;
        f.page(8).fill(0);
        assert_eq!(f.census().blank, blank + 1);
        f.free(8);
        assert_eq!(f.census().blank, blank);
        f.claim(9, 128, PAGE_TYPE_POINTER, 0);
        assert_eq!(f.census().blank, blank - 1);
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
        // 没有事务状态时,什么都无法判断。
        assert_eq!(View::blind(PS as u16).state(7), State::Unknown);
    }

    #[test]
    fn view_survives_saving() {
        let mut f = Fake::new(PER_TIP + 20, 10);
        f.state(11, 3);
        f.header(3, 9);
        let view = View::read(&mut Cursor::new(&f.0), PS as u16).unwrap();
        assert_eq!(view.tips.len(), 2);
        let mut saved = Vec::new();
        view.write_to(&mut saved).unwrap();
        assert_eq!(View::read_from(&mut &saved[..]).unwrap(), view);
    }

    #[test]
    fn old_versions_are_restored_from_differences() {
        // 4 个相同,1 个不同,2 个相同,2 个不同;超出长度的忽略。
        let changes = [-4i8 as u8, 1, 0xAA, -2i8 as u8, 5, 0xBB, 0xCC, 0xDD];
        assert_eq!(apply_changes((0..9).collect(), &changes), [0, 1, 2, 3, 0xAA, 5, 6, 0xBB, 0xCC]);
        assert_eq!(apply_changes(vec![1, 2], &[-100i8 as u8, 3, 9, 9, 9]), [1, 2]);
        assert_eq!(apply_changes(vec![1, 2], &[]), [1, 2]);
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
