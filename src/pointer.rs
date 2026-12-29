//! 指针页:每张表的数据页目录。目录损坏时数据页往往完好,引擎却看不到其中的记录。
//!
//! [`Directory`] 是从文件中读出的目录,以及它与数据页不一致的地方;[`rebuild`] 据此改正副本中的指针页。
//! 不经过引擎。必须在引擎第一次打开文件之前读取和改正。

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::{
    census::{long, out_of_memory, read_page, word, Census, Fate, Older, View, HDR_OLDEST},
    rawpage::{line_of, primary_rows, row, unpack, PageRef, RECORD_HEADER_LEN},
};

pub(crate) const PAGE_TYPE_PIP: u8 = 2;
pub(crate) const PAGE_TYPE_TIP: u8 = 3;
pub(crate) const PAGE_TYPE_POINTER: u8 = 4;
/// 文件头中 `RDB$PAGES` 第一个指针页的位置。
pub(crate) const HDR_PAGES: usize = 20;
/// 空闲页清单:页头和一个 4 字节的数之后就是位图。
const BITS_START: usize = 20;

// 指针页:页头 16 字节,序号、下一页各 4 字节,项数、表号各 2 字节,最低和最高的有空位的项各 2 字节,
// 然后是各数据页的页号,最后每个数据页 2 位。以下是在页中的位置。
const FLAGS: usize = 1;
const CHECKSUM: usize = 2;
const GENERATION: usize = 4;
const SEQUENCE: usize = 16;
const NEXT: usize = 20;
pub(crate) const COUNT: usize = 24;
pub(crate) const RELATION: usize = 26;
const MIN_SPACE: usize = 28;
pub(crate) const START: usize = 32;
/// 页头中的标志:这张表的最后一个指针页。
const LAST: u8 = 1;
/// 2.5 的引擎不计算校验和,一律写这个数,读到别的数就报错。
const NO_CHECKSUM: u16 = 12345;
/// 数据页页头中的标志:页已满、存有大的内容。指针页末尾的 2 位是它们的副本。
const FULL: u8 = 2;
const LARGE: u8 = 4;

/// 系统表的编号都比它小。
pub(crate) const FIRST_USER_TABLE: u16 = 128;
/// `RDB$PAGES` 的表号,以及一条记录解压后的长度。
pub(crate) const RDB_PAGES: u16 = 0;
pub(crate) const PAGES_LEN: usize = 18;

/// 一个指针页最多登记多少个数据页:每个占 4 字节和 2 位。
pub(crate) fn slots_per_page(page_size: u16) -> u32 {
    (u32::from(page_size) - START as u32) * 8 / 34
}

/// 一张表的目录怎样改正了。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rebuilt {
    pub relation: u16,
    /// 重建的指针页数。
    pub pages: u32,
    /// 在其他指针页中改正的登记项数。
    pub slots: u32,
    /// 有记录丢在那里、却没有补上的位置:分不清哪一页正确,或者那一页中有不知道有没有提交的记录。
    pub left: u32,
    /// 重建的指针页中找不到数据页的位置,以及其他指针页中清空了、又没有补上的项。
    /// 删除记录、中断的写入也会留下空位置,所以不一定是损坏。
    pub gaps: u32,
}

/// 目录有损坏、但从文件中看不出应当怎样改正的表。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub relation: u16,
    pub reason: String,
}

/// 指针页中的数据页:在页中的第几项、页号。
fn entries(page: &[u8]) -> impl Iterator<Item = (u32, u32)> + '_ {
    let count = u32::from(word(page, COUNT)).min(slots_per_page(page.len() as u16));
    (0..count).map(|i| (i, long(page, START + 4 * i as usize))).filter(|e| e.1 != 0)
}

/// `RDB$PAGES` 中的一条记录:系统和各表的第几个某类页在哪里。
pub(crate) struct Claim {
    pub relation: u16,
    pub kind: u16,
    pub sequence: u32,
    pub page: u32,
}

impl Claim {
    /// 4 字节空值标志、页号、表号、序号、页类型。
    fn parse(data: &[u8]) -> Option<Claim> {
        let r = unpack(data, PAGES_LEN)?;
        Some(Claim { page: long(&r, 4), relation: word(&r, 8), sequence: long(&r, 12), kind: word(&r, 16) })
    }
}

/// 读出 `RDB$PAGES` 的全部内容。没有 `view` 时只看各记录最新的版本,不管它有没有提交。
///
/// 不知道有没有提交的也算:这里只用来找目录在哪里,有几种说法时不会采用。
pub(crate) fn catalog(f: &mut (impl Read + Seek), page_size: u16, view: Option<&View>) -> io::Result<Vec<Claim>> {
    let (mut found, mut olds, mut pointer) = (Vec::new(), Vec::new(), vec![0; page_size.into()]);
    let mut page = pointer.clone();
    if !read_page(f, 0, &mut page)? {
        return Ok(found);
    }
    let mut next = long(&page, HDR_PAGES);
    let mut sequence = 0;
    // 序号必须依次增加,所以指针页连成一圈时也会结束。
    while next != 0 && read_page(f, next, &mut pointer)? && is_pointer(&pointer, RDB_PAGES, sequence) {
        sequence += 1;
        next = long(&pointer, NEXT);
        for (_, number) in entries(&pointer) {
            if !read_page(f, number, &mut page)? {
                continue;
            }
            primary_rows(&page, RDB_PAGES, |record, offset| {
                let fate = view.map_or_else(|| View::newest(&page, offset), |v| v.version(&page, offset, true));
                match fate {
                    Fate::Live | Fate::Unknown => {
                        found.extend(row(&page, line_of(record, page_size)).and_then(|r| Claim::parse(&page[r][RECORD_HEADER_LEN..])));
                    }
                    Fate::Older(page, line) => olds.push(Older { page, line, relation: RDB_PAGES, listed: true, from: 0 }),
                    _ => {}
                }
            });
        }
    }
    if let Some(view) = view {
        view.resolve(f, &mut olds, |_, fate, version| {
            if matches!(fate, Fate::Live | Fate::Unknown) {
                found.extend(version.and_then(|v| Claim::parse(&v[RECORD_HEADER_LEN..])));
            }
        })?;
    }
    Ok(found)
}

fn is_pointer(page: &[u8], relation: u16, sequence: u32) -> bool {
    page[0] == PAGE_TYPE_POINTER && word(page, RELATION) == relation && long(page, SEQUENCE) == sequence
}

/// 空闲页清单中标为空闲的页,每页一位。清单读不出来的部分不算空闲。
pub(crate) struct Free(Vec<u8>);

impl Free {
    pub fn read(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Free> {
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

    pub fn contains(&self, page: u32) -> bool {
        self.0.get(page as usize / 8).is_some_and(|b| b >> (page % 8) & 1 == 1)
    }

    /// 这个位置是空闲页清单自己的。
    fn is_list(page: u32, page_size: u16) -> bool {
        page == 1 || (page + 1) % ((u32::from(page_size) - BITS_START as u32) * 8) == 0
    }
}

/// 一个指针页的一项:哪张表的第几个数据页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Slot {
    pub relation: u16,
    pub sequence: u32,
}

impl From<PageRef> for Slot {
    fn from(p: PageRef) -> Slot {
        Slot { relation: p.relation, sequence: p.sequence }
    }
}

/// 每一页登记在哪一项中,取自各用户表完好的指针页。每页 6 字节。
pub(crate) struct Names {
    /// 表号,0 表示没有登记。
    relation: Vec<u16>,
    sequence: Vec<u32>,
    /// 同一页的其余各次登记,按页号排列。正常的库中为空。
    more: Vec<(u32, Slot)>,
    pub free: Free,
}

impl Names {
    fn new(pages: u32, free: Free) -> io::Result<Names> {
        let mut names = Names { relation: Vec::new(), sequence: Vec::new(), more: Vec::new(), free };
        names.relation.try_reserve_exact(pages as usize).map_err(out_of_memory)?;
        names.sequence.try_reserve_exact(pages as usize).map_err(out_of_memory)?;
        names.relation.resize(pages as usize, 0);
        names.sequence.resize(pages as usize, 0);
        Ok(names)
    }

    /// 返回 false 表示超出文件末尾。
    fn add(&mut self, page: u32, slot: Slot) -> io::Result<bool> {
        let at = page as usize;
        match self.relation.get(at) {
            None => return Ok(false),
            Some(0) => (self.relation[at], self.sequence[at]) = (slot.relation, slot.sequence),
            Some(_) => {
                self.more.try_reserve(1).map_err(out_of_memory)?;
                self.more.push((page, slot));
            }
        }
        Ok(true)
    }

    pub fn of(&self, page: u32) -> impl Iterator<Item = Slot> + '_ {
        let relation = self.relation.get(page as usize).copied().unwrap_or(0);
        let first = (relation != 0).then(|| Slot { relation, sequence: self.sequence[page as usize] });
        let from = if first.is_some() { self.more.partition_point(|m| m.0 < page) } else { self.more.len() };
        first.into_iter().chain(self.more[from..].iter().take_while(move |m| m.0 == page).map(|m| m.1))
    }

    pub fn is_free(&self, page: u32) -> bool {
        self.free.contains(page)
    }

    /// 已经释放、但内容还留在文件中的页:空闲页清单说它空闲,并且没有登记在这张表的目录中。
    /// 删除表时,它的数据页原样留着。
    pub fn released(&self, relation: u16, page: u32) -> bool {
        self.free.contains(page) && !self.of(page).any(|s| s.relation == relation)
    }
}

/// 指针页在哪里。
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    page: u32,
    /// 页中记着的下一页,以及是不是最后一页。不是这张表的第几个指针页(已损坏)时为 None。
    link: Option<(u32, bool)>,
}

/// 数据页有多大的必要登记到目录中。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Need {
    /// 只有已删除的内容、旧版本等。引擎按页号直接找到旧版本,不需要登记。
    Nothing,
    /// 有 BLOB,没有看过有没有记录在用。
    Perhaps,
    /// 有记录在用其中的 BLOB。
    Blobs,
    /// 有有效的记录。
    Rows,
}

/// 应当登记、却没有登记在正确位置的数据页。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Missing {
    pub at: PageRef,
    /// 页头中的标志。
    pub flags: u8,
    pub need: Need,
    /// 其中没有提交、引擎却会当作已提交的记录,最早的事务编号。没有时为 `u32::MAX`。
    pub undone: u32,
    /// 不能补上:其中有不知道有没有提交的记录,或者没有办法让引擎认出没有提交的记录。
    pub blocked: bool,
}

/// 登记在错误位置的一页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Wrong {
    pub slot: Slot,
    pub page: u32,
    /// 那里有另一个数据页,引擎会当作正确的来读。否则引擎读到它时会报错。
    pub misleads: bool,
}

/// 各用户表的指针页,以及与数据页不一致的地方。
#[derive(Clone, Default, PartialEq)]
pub struct Directory {
    page_size: u16,
    /// 文件头中的 [`HDR_OLDEST`]。
    oldest: u32,
    /// 引擎应当从哪个事务开始看状态。更早的事务的状态没有意义或者读不出来。
    pub(crate) oldest_needed: u32,
    /// 表号 → 依次的各个指针页。
    tables: BTreeMap<u16, Vec<Place>>,
    /// 之后的指针页在哪里无法确定的表,以及原因。
    unsure: BTreeMap<u16, &'static str>,
    /// 按位置排列,每个位置最多一项。
    pub(crate) missing: Vec<Missing>,
    /// 有几页都像是正确的那一页,内容又不同。
    pub(crate) rivals: BTreeSet<Slot>,
    /// 按位置排列。
    pub(crate) wrong: Vec<Wrong>,
}

/// 指针页可能很多,日志中只写与数据页不一致的地方。
impl fmt::Debug for Directory {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let pages = self.tables.values().map(Vec::len).sum::<usize>();
        write!(f, "{} 张表 {pages} 个指针页,损坏的表 {:?}", self.tables.len(), self.damaged())?;
        write!(f, ",没有登记的 {} 页,登记错的 {} 项,无法确定 {} 处", self.missing.len(), self.wrong.len(), self.rivals.len())
    }
}

impl Directory {
    /// 找到并读出各用户表的指针页。引擎也是先看 `RDB$PAGES`,其中没有的再看前一个指针页记着的下一页。
    pub(crate) fn read(f: &mut (impl Read + Seek), page_size: u16, view: &View) -> io::Result<(Directory, Names)> {
        let pages = u32::try_from(f.seek(SeekFrom::End(0))? / u64::from(page_size)).unwrap_or(u32::MAX);
        let mut names = Names::new(pages, Free::read(f, page_size)?)?;
        let mut directory = Directory { page_size, oldest: view.oldest, oldest_needed: view.oldest, ..Directory::default() };
        let mut claims: BTreeMap<Slot, Vec<u32>> = BTreeMap::new();
        // 这个位置在 `RDB$PAGES` 中出现了几次。
        let mut uses: BTreeMap<u32, u32> = BTreeMap::new();
        for c in catalog(f, page_size, Some(view))? {
            *uses.entry(c.page).or_default() += 1;
            if c.kind == u16::from(PAGE_TYPE_POINTER) && c.relation >= FIRST_USER_TABLE {
                claims.entry(Slot { relation: c.relation, sequence: c.sequence }).or_default().push(c.page);
            }
        }
        let mut page = vec![0; page_size.into()];
        while let Some(relation) = claims.keys().next().map(|s| s.relation) {
            let mut places: Vec<Place> = Vec::new();
            let mut next = 0;
            let why = loop {
                let sequence = places.len() as u32;
                let listed = claims.remove(&Slot { relation, sequence }).unwrap_or_default();
                let mut good = None;
                for &at in listed.iter().chain(Some(&next).filter(|&&n| n != 0)) {
                    if read_page(f, at, &mut page)? && is_pointer(&page, relation, sequence) {
                        good = Some(at);
                        break;
                    }
                }
                if let Some(at) = good {
                    next = long(&page, NEXT);
                    places.push(Place { page: at, link: Some((next, page[FLAGS] & LAST != 0)) });
                    let first = sequence * slots_per_page(page_size);
                    for (i, number) in entries(&page) {
                        let slot = Slot { relation, sequence: first + i };
                        if !names.add(number, slot)? {
                            directory.wrong.push(Wrong { slot, page: number, misleads: false });
                        }
                    }
                    continue;
                }
                next = 0;
                match listed[..] {
                    [] if claims.range(Slot { relation, sequence }..).next().is_some_and(|c| c.0.relation == relation) => {
                        break Some("中间缺少一段目录,不知道它在哪里")
                    }
                    [] => break None,
                    [at] if at >= pages => break Some("目录的一部分在文件末尾之后,已经丢失"),
                    [at] if at == 0 || uses[&at] > 1 || names.free.contains(at) || Free::is_list(at, page_size) => {
                        break Some("记录目录位置的内容不可信")
                    }
                    [at] => places.push(Place { page: at, link: None }),
                    _ => break Some("目录的位置有几种说法"),
                }
            };
            if let Some(why) = why {
                directory.unsure.insert(relation, why);
                claims.retain(|s, _| s.relation != relation);
            }
            directory.tables.insert(relation, places);
        }
        names.more.sort_unstable();
        Ok((directory, names))
    }

    /// 损坏了的指针页的位置。那里现在的内容,无论是什么,都不属于它自称的地方。
    pub(crate) fn lost_places(&self) -> BTreeSet<u32> {
        self.tables.values().flatten().filter(|p| p.link.is_none()).map(|p| p.page).collect()
    }

    /// 损坏的指针页的位置上,是另一张表正在使用的数据页。
    pub(crate) fn taken(&mut self, page: u32) {
        for (&relation, places) in &self.tables {
            if places.iter().any(|p| p.page == page) {
                self.unsure.insert(relation, "目录的位置已有别的内容");
            }
        }
    }

    /// 这一项在哪个指针页上。
    fn place(&self, slot: Slot) -> Option<Place> {
        let sequence = slot.sequence / slots_per_page(self.page_size);
        self.tables.get(&slot.relation)?.get(sequence as usize).copied()
    }

    /// 这一项所在的指针页是完好的。
    pub(crate) fn readable(&self, slot: Slot) -> bool {
        self.place(slot).is_some_and(|p| p.link.is_some())
    }

    /// 这一项登记的页号,没有登记或读不出来时为 0。`page` 是上次读的指针页,位置相近时不必再读。
    pub(crate) fn entry(&self, f: &mut (impl Read + Seek), slot: Slot, last: &mut (u32, Vec<u8>)) -> io::Result<u32> {
        let Some(Place { page, link: Some(_) }) = self.place(slot) else { return Ok(0) };
        if last.0 != page {
            last.1.resize(self.page_size.into(), 0);
            if !read_page(f, page, &mut last.1)? {
                return Ok(0);
            }
            last.0 = page;
        }
        let i = slot.sequence % slots_per_page(self.page_size);
        Ok(if i < u32::from(word(&last.1, COUNT)) { long(&last.1, START + 4 * i as usize) } else { 0 })
    }

    /// `wrong` 中这一项的位置。
    pub(crate) fn is_wrong(&self, slot: Slot) -> bool {
        self.wrong.binary_search_by_key(&slot, |w| w.slot).is_ok()
    }

    /// 这个没有登记的数据页应当补上。指针页完好时,中断的写入也会留下没有登记的 BLOB,所以要确实有用。
    fn wanted(&self, m: &Missing) -> bool {
        let used = m.need > Need::Perhaps || m.need == Need::Perhaps && self.place(m.at.into()).is_some_and(|p| p.link.is_none());
        used && !m.blocked
    }

    /// 目录有损坏的表。登记的数据页自己损坏了不算:那时改动目录救不回任何东西。
    pub fn damaged(&self) -> BTreeSet<u16> {
        let missing = self.missing.iter().filter(|m| m.need > Need::Perhaps).map(|m| m.at.relation);
        let wrong = self.wrong.iter().filter(|w| w.misleads).map(|w| w.slot.relation);
        let broken = self.tables.iter().filter(|(_, places)| {
            // 下一个指针页就在那里,前一页却没有指向它。
            let linked = |w: &[Place]| w[1].link.is_none() || w[0].link.map_or(true, |link| link == (w[1].page, false));
            places.iter().any(|p| p.link.is_none()) || !places.windows(2).all(linked)
        });
        missing.chain(wrong).chain(self.rivals.iter().map(|s| s.relation)).chain(broken.map(|t| *t.0)).collect()
    }

    /// 一张表的 `missing`。
    fn missing_of(&self, relation: u16) -> impl Iterator<Item = &Missing> + Clone {
        let first = self.missing.partition_point(|m| m.at.relation < relation);
        self.missing[first..].iter().take_while(move |m| m.at.relation == relation)
    }

    /// 一张表的 `rivals`。
    fn rivals_of(&self, relation: u16) -> impl Iterator<Item = Slot> + '_ {
        self.rivals.range(Slot { relation, sequence: 0 }..).copied().take_while(move |s| s.relation == relation)
    }

    /// 不能确定一张表的目录应当是什么样子时,返回原因。
    fn undecided(&self, relation: u16) -> Option<&'static str> {
        if let Some(why) = self.unsure.get(&relation) {
            return Some(why);
        }
        let missing = self.missing_of(relation).filter(|m| m.need > Need::Perhaps).map(|m| m.at.into());
        missing.chain(self.rivals_of(relation)).any(|s| self.place(s).is_none()).then_some("有一部分目录不知道在哪里")
    }
}

/// 改正副本中的指针页。没有损坏的表一个字节也不改。
///
/// 补上的页中有引擎会误认为已提交的记录时,还要改文件头中的 [`HDR_OLDEST`],让引擎去看那些事务的状态。
///
/// 分不清哪一页正确、或者那一页中有不知道有没有提交的记录时,那个位置留空,其余的照样重建。
/// 不知道目录在哪里的表不重建,只去掉其中指向别处的项:引擎会把那里的内容当作这张表的记录。
pub fn rebuild(f: &mut (impl Read + Write + Seek), census: &Census) -> io::Result<(Vec<Rebuilt>, Vec<Skipped>)> {
    let directory = &census.directory;
    let (mut rebuilt, mut skipped) = (Vec::new(), Vec::new());
    let mut oldest = u32::MAX;
    for relation in directory.damaged() {
        let undecided = directory.undecided(relation);
        let done = write_table(f, directory, relation, undecided.is_some(), &mut oldest)?;
        match undecided {
            Some(reason) => skipped.push(Skipped { relation, reason: reason.into() }),
            None => rebuilt.push(done),
        }
    }
    if oldest < directory.oldest {
        f.seek(SeekFrom::Start(HDR_OLDEST as u64))?;
        f.write_all(&directory.oldest_needed.to_le_bytes())?;
    }
    f.flush()?;
    Ok((rebuilt, skipped))
}

/// `only_wrong` 时只改正指向别处的项。`oldest` 是补上的各页中 [`Missing::undone`] 最小的。
fn write_table(
    f: &mut (impl Read + Write + Seek),
    directory: &Directory,
    relation: u16,
    only_wrong: bool,
    oldest: &mut u32,
) -> io::Result<Rebuilt> {
    let per_page = slots_per_page(directory.page_size);
    let mut done = Rebuilt { relation, ..Rebuilt::default() };
    // 有数据页、却没有补上的位置,以及其中有记录丢在那里的。
    let mut skipped: BTreeSet<u32> = directory.rivals_of(relation).map(|s| s.sequence).collect();
    let mut left = skipped.clone();
    let places = directory.tables.get(&relation).map_or(&[][..], |p| p);
    let wrong = directory.wrong.partition_point(|w| w.slot.relation < relation);
    let mut wrong = directory.wrong[wrong..].iter().take_while(|w| w.slot.relation == relation).peekable();
    let mut missing = directory.missing_of(relation).peekable();
    let mut page = vec![0; directory.page_size.into()];
    for (i, place) in places.iter().enumerate() {
        let (first, end) = (i as u32 * per_page, (i as u32 + 1) * per_page);
        // 先去掉错的,再补上缺的。
        let mut changes: BTreeMap<u32, (u32, u8)> = BTreeMap::new();
        while let Some(w) = wrong.next_if(|w| w.slot.sequence < end) {
            if w.misleads || !only_wrong {
                changes.insert(w.slot.sequence - first, (0, 0));
            }
        }
        while let Some(m) = missing.next_if(|m| m.at.sequence < end) {
            let slot = m.at.sequence - first;
            if !directory.wanted(m) {
                skipped.insert(m.at.sequence);
                if m.need > Need::Perhaps {
                    left.insert(m.at.sequence);
                }
            } else if !only_wrong || changes.contains_key(&slot) {
                changes.insert(slot, (m.at.page, m.flags));
                *oldest = m.undone.min(*oldest);
            }
        }
        let new = place.link.is_none();
        if new && only_wrong {
            continue;
        }
        if new {
            page.fill(0);
            page[0] = PAGE_TYPE_POINTER;
            put(&mut page, CHECKSUM, &NO_CHECKSUM.to_le_bytes());
            put(&mut page, GENERATION, &1u32.to_le_bytes());
            put(&mut page, SEQUENCE, &(i as u32).to_le_bytes());
            put(&mut page, RELATION, &relation.to_le_bytes());
            done.pages += 1;
        } else {
            if !read_page(f, place.page, &mut page)? {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done.slots += changes.len() as u32;
        }
        let before = page.clone();
        for (&slot, &(number, flags)) in &changes {
            set_entry(&mut page, slot, number, flags);
        }
        if new {
            // 最后一个指针页的末尾在哪里,已经无法知道。
            let end = if i + 1 < places.len() { per_page } else { word(&page, COUNT).into() };
            let empty = (0..end).filter(|&slot| long(&page, START + 4 * slot as usize) == 0);
            done.gaps += empty.filter(|slot| !skipped.contains(&(first + slot))).count() as u32;
        }
        if !only_wrong {
            // 最后一项之后留着没有补上的页号时,引擎添加新页会出错。
            for slot in u32::from(word(&page, COUNT)).min(per_page)..per_page {
                put(&mut page, START + 4 * slot as usize, &[0; 4]);
                set_bits(&mut page, slot, 0);
            }
            let next = places.get(i + 1).map_or(0, |p| p.page);
            put(&mut page, NEXT, &next.to_le_bytes());
            page[FLAGS] = page[FLAGS] & !LAST | if next == 0 { LAST } else { 0 };
        }
        if !new {
            // 不管那里现在有什么页,原来登记的可能是损坏了的另一页。
            let entry = |page: &[u8], slot: u32| long(page, START + 4 * slot as usize);
            let cleared = (0..per_page).filter(|&slot| entry(&before, slot) != 0 && entry(&page, slot) == 0);
            done.gaps += cleared.filter(|slot| !left.contains(&(first + slot))).count() as u32;
        }
        if new || page != before {
            f.seek(SeekFrom::Start(u64::from(place.page) * page.len() as u64))?;
            f.write_all(&page)?;
        }
    }
    done.left = left.len() as u32;
    Ok(done)
}

fn put(page: &mut [u8], at: usize, bytes: &[u8]) {
    page[at..at + bytes.len()].copy_from_slice(bytes);
}

/// 写第 `slot` 项的 2 位。
fn set_bits(page: &mut [u8], slot: u32, flags: u8) {
    let bits = u8::from(flags & FULL != 0) | u8::from(flags & LARGE != 0) << 1;
    let (at, shift) = (START + 4 * slots_per_page(page.len() as u16) as usize + slot as usize / 4, slot % 4 * 2);
    page[at] = page[at] & !(3 << shift) | bits << shift;
}

/// 登记第 `slot` 项,`number` 为 0 时清空。`flags` 是数据页页头中的标志。
fn set_entry(page: &mut [u8], slot: u32, number: u32, flags: u8) {
    let per_page = slots_per_page(page.len() as u16);
    let count = u32::from(word(page, COUNT)).min(per_page);
    // 项数之后的内容引擎不看,可能是以前留下的。
    for i in count..slot {
        put(page, START + 4 * i as usize, &[0; 4]);
    }
    put(page, START + 4 * slot as usize, &number.to_le_bytes());
    let mut count = count.max(slot + 1);
    while count > 0 && long(page, START + 4 * (count as usize - 1)) == 0 {
        count -= 1;
    }
    put(page, COUNT, &(count as u16).to_le_bytes());
    set_bits(page, slot, flags);
    let lowest = u32::from(word(page, MIN_SPACE)).min(slot);
    put(page, MIN_SPACE, &(lowest as u16).to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        census::tests::{put, Fake, PS},
        rawpage::BLOB,
    };
    use std::io::Cursor;

    /// 一个指针页的项数。
    const PER: u32 = (PS as u32 - 32) * 8 / 34;
    const ROW: &[(u32, u16)] = &[(5, 0)];

    /// 改正之后的文件和结果。
    fn fixed(f: &Fake) -> (Fake, Vec<Rebuilt>, Vec<Skipped>) {
        let census = f.census();
        assert_eq!(census.failed, None);
        let mut file = Cursor::new(f.0.clone());
        let (rebuilt, skipped) = rebuild(&mut file, &census).unwrap();
        let mut new = f.clone();
        new.0 = file.into_inner();
        // 再来一次不会再有改动。
        if skipped.is_empty() && rebuilt.iter().all(|r| r.left == 0) {
            assert_eq!(new.census().directory.damaged(), BTreeSet::new());
        }
        // 空位置另外测试。
        (new, rebuilt.into_iter().map(|r| Rebuilt { gaps: 0, ..r }).collect(), skipped)
    }

    fn pages(relation: u16, pages: u32, slots: u32) -> Vec<Rebuilt> {
        vec![Rebuilt { relation, pages, slots, ..Rebuilt::default() }]
    }

    /// 同上,有几处留空了。
    fn left(pages: u32, slots: u32, left: u32) -> Vec<Rebuilt> {
        vec![Rebuilt { relation: 128, pages, slots, left, gaps: 0 }]
    }

    fn untouched(f: &Fake) {
        let (new, rebuilt, skipped) = fixed(f);
        assert!(new.0 == f.0 && rebuilt.is_empty() && skipped.is_empty(), "{rebuilt:?} {skipped:?}");
    }

    /// 表 128 有三个指针页(6、7、8)和四个数据页(10 到 13),表 129 有一个指针页(9)和一个数据页(14)。
    fn three() -> Fake {
        let mut f = Fake::new(20, 24);
        f.state(5, 3);
        for (page, sequence) in [(10, 0), (11, 1), (12, PER + 3), (13, 2 * PER)] {
            f.data_at(page, 128, sequence, ROW);
            f.page(page)[1] = FULL;
        }
        f.data_at(14, 129, 0, &[(5, 0), (5, 0)]);
        f.pointer_at(6, 128, 0, 7, &[(0, 10), (1, 11)]);
        f.pointer_at(7, 128, 1, 8, &[(3, 12)]);
        f.pointer_at(8, 128, 2, 0, &[(0, 13)]);
        f.pointer_at(9, 129, 0, 0, &[(0, 14)]);
        let bits = START + 4 * PER as usize;
        f.page(6)[bits] = 1 | 1 << 2;
        f.page(7)[bits] = 1 << 6;
        f.page(8)[bits] = 1;
        f
    }

    /// 除了页头中的修改次数,以及引擎用来找空位的两个数,与原来一样。
    fn same_pointers(a: &Fake, b: &Fake) {
        let (mut a, mut b) = (a.clone(), b.clone());
        for n in 6..10 {
            for f in [&mut a, &mut b] {
                put(f.page(n), GENERATION, &[0; 4]);
                put(f.page(n), MIN_SPACE, &[0; 4]);
            }
            assert_eq!(a.page(n), b.page(n), "第 {n} 页");
        }
    }

    #[test]
    fn healthy_directories_are_untouched() {
        untouched(&three());
        // 只记在前一页中、`RDB$PAGES` 没有的指针页,引擎也找得到。
        let mut f = three();
        f.forget(8);
        untouched(&f);
        // 中断的插入:没有登记,没有一条提交过;已释放的页;只存放长记录后半部分的页;没有记录在用的 BLOB。
        f.data_at(15, 128, 2, &[(11, 0), (11, 0)]);
        f.data_at(16, 128, 3, ROW);
        f.free(16);
        f.data_at(17, 128, 4, ROW);
        f.page(17)[1] = 1;
        f.data_at(18, 128, 5, &[(0, BLOB)]);
        // 位置已经有正确的一页。
        f.data_at(19, 128, 1, ROW);
        // 删除了的表留下的页。
        f.data_at(20, 200, 0, ROW);
        let (new, _, _) = fixed(&f);
        assert!(new.0 == f.0);
        assert_eq!(f.census().live[&128], 4);
    }

    #[test]
    fn lost_pointer_pages_are_rebuilt() {
        for n in 6..9 {
            let mut f = three();
            f.page(n).fill(0);
            let (new, rebuilt, _) = fixed(&f);
            assert_eq!(rebuilt, pages(128, 1, 0), "{n}");
            same_pointers(&new, &three());
        }
        // 全部损坏,其中一页写上了别的内容。
        let mut f = three();
        let copy = f.page(12).to_vec();
        f.page(6).copy_from_slice(&copy);
        f.page(7).fill(0xff);
        let copy = f.page(9).to_vec();
        f.page(8).copy_from_slice(&copy);
        assert_eq!(f.census().live[&128], 4);
        let (new, rebuilt, _) = fixed(&f);
        assert_eq!(rebuilt, pages(128, 3, 0));
        same_pointers(&new, &three());
    }

    #[test]
    fn wrong_entries_are_corrected() {
        let entry = |f: &mut Fake, n: usize, i: usize, page: u32| put(f.page(n), START + 4 * i, &page.to_le_bytes());
        // 空的;别的表的;登记了两次;不是数据页;超出文件末尾。
        for (page, repeated) in [(0, 0), (14, 2), (10, 1), (4, 0), (999, 0)] {
            let mut f = three();
            entry(&mut f, 6, 1, page);
            let c = f.census();
            assert_eq!((c.live[&128], c.repeated.get(&128).copied().unwrap_or(0)), (4, repeated), "{page}");
            let (new, rebuilt, _) = fixed(&f);
            assert_eq!(rebuilt, pages(128, 0, 1), "{page}");
            same_pointers(&new, &three());
        }
        // 两项交换:记录数不变。
        let mut f = three();
        entry(&mut f, 6, 0, 11);
        entry(&mut f, 6, 1, 10);
        assert_eq!((f.census().repeated, f.census().unlinked), Default::default());
        let (new, rebuilt, _) = fixed(&f);
        assert_eq!(rebuilt, pages(128, 0, 2));
        same_pointers(&new, &three());
        // 多出来的一项,没有对应的数据页。
        let mut f = three();
        entry(&mut f, 7, 4, 14);
        put(f.page(7), COUNT, &5u16.to_le_bytes());
        let (new, _, _) = fixed(&f);
        same_pointers(&new, &three());
        // 项数太少。
        let mut f = three();
        put(f.page(6), COUNT, &1u16.to_le_bytes());
        assert_eq!(f.census().unlinked, [(128, 1)].into());
        same_pointers(&fixed(&f).0, &three());
    }

    /// 引擎在末尾添加新的一页时,那里必须是空的,否则停止工作。
    #[test]
    fn nothing_is_left_after_the_last_entry() {
        let mut f = three();
        // 第三项的页中没有有效的记录,不补上。
        f.data_at(15, 128, 2, &[(11, 0), (0, BLOB)]);
        put(f.page(6), START + 8, &15u32.to_le_bytes());
        f.page(6)[START + 4 * PER as usize] |= 1 << 4;
        put(f.page(6), COUNT, &1u16.to_le_bytes());
        let (new, rebuilt, _) = fixed(&f);
        assert_eq!(rebuilt, pages(128, 0, 1));
        same_pointers(&new, &three());
    }

    /// 数据页的位置上写了另一页的副本:引擎把那些记录读两次,而真正的内容已经没有了。
    #[test]
    fn copies_of_other_pages_do_not_count() {
        let mut f = three();
        let copy = f.page(10).to_vec();
        f.page(11).copy_from_slice(&copy);
        let c = f.census();
        assert_eq!((c.live[&128], &c.repeated), (3, &[(128, 1)].into()));
        let (mut new, rebuilt, _) = fixed(&f);
        assert_eq!(rebuilt, pages(128, 0, 1));
        assert_eq!((word(new.page(6), COUNT), long(new.page(6), START)), (1, 10));
        assert_eq!(new.census().repeated, BTreeMap::new());
    }

    /// 引擎把空出来的位置给了新的一页:原来那一页的记录补不回去,但要算作找不到的。
    #[test]
    fn rows_of_a_replaced_page_are_told() {
        let mut f = three();
        f.data_at(15, 128, 1, &[(5, 0), (5, 0), (11, 0)]);
        let c = f.census();
        assert_eq!((c.live[&128], &c.unlinked, &c.repeated), (6, &[(128, 2)].into(), &BTreeMap::new()));
        untouched(&f);
        // 只是另一页的副本,不算。
        let copy = f.page(11).to_vec();
        f.page(15).copy_from_slice(&copy);
        assert_eq!((f.census().live[&128], f.census().unlinked), (4, BTreeMap::new()));
        untouched(&f);
    }

    /// 数据页自己损坏了,与目录无关。
    #[test]
    fn damaged_data_pages_are_not_blamed_on_the_directory() {
        let mut f = three();
        f.page(11).fill(0);
        untouched(&f);
    }

    #[test]
    fn undecided_tables_are_left_alone() {
        let reason = |f: &Fake| {
            let (new, rebuilt, skipped) = fixed(f);
            assert!(new.0 == f.0 && rebuilt.is_empty(), "{rebuilt:?}");
            assert_eq!(skipped.len(), 1);
            assert_eq!(skipped[0].relation, 128);
            skipped[0].reason.clone()
        };
        // `RDB$PAGES` 中没有它,或者缺少一段。
        let mut f = three();
        (6..9).for_each(|n| f.forget(n));
        assert!(reason(&f).contains("不知道在哪里"));
        let mut f = three();
        f.page(6).fill(0);
        f.forget(7);
        assert!(reason(&f).contains("中间缺少"));
        let mut f = three();
        f.page(7).fill(0);
        f.forget(8);
        assert!(reason(&f).contains("不知道在哪里"));
        // 那个位置标为空闲,或者属于别的表,或者在文件末尾之后。
        let mut f = three();
        f.page(7).fill(0);
        f.free(7);
        assert!(reason(&f).contains("不可信"));
        let mut f = three();
        f.data_at(6, 129, 1, ROW);
        put(f.page(9), START + 4, &6u32.to_le_bytes());
        put(f.page(9), COUNT, &2u16.to_le_bytes());
        assert!(reason(&f).contains("已有别的内容"));
        let mut f = three();
        f.forget(8);
        f.claim(1000, 128, PAGE_TYPE_POINTER, 2);
        put(f.page(7), NEXT, &1000u32.to_le_bytes());
        assert!(reason(&f).contains("文件末尾之后"));
    }

    /// 无法重建的表,也不能让引擎把别的内容当作它的记录。
    #[test]
    fn misleading_entries_of_undecided_tables_are_removed() {
        let mut f = three();
        f.page(7).fill(0);
        f.free(7);
        put(f.page(6), START + 4, &14u32.to_le_bytes());
        let (mut new, rebuilt, skipped) = fixed(&f);
        assert_eq!((rebuilt.len(), skipped.len()), (0, 1));
        assert_eq!(long(new.page(6), START + 4), 11);
        assert_eq!(new.page(7), [0; PS]);
        assert_eq!(new.census().repeated, BTreeMap::new());
    }

    #[test]
    fn broken_links_are_corrected() {
        for (n, next, last) in [(6, 0u32, 1), (7, 9, 0), (7, 8, 1)] {
            let mut f = three();
            put(f.page(n), NEXT, &next.to_le_bytes());
            f.page(n)[FLAGS] = last;
            let (new, rebuilt, _) = fixed(&f);
            assert_eq!(rebuilt, pages(128, 0, 0), "{n} {next}");
            same_pointers(&new, &three());
        }
    }

    /// 第 10 页的记录使用第 `sequence` 个数据页第 `line` 行的 BLOB。
    fn use_blob(f: &mut Fake, transaction: u32, sequence: u32, line: u32) {
        let per_page = crate::rawpage::max_records_per_page(PS as u16) as u32;
        // 记录:4 字节空值标志,然后是 BLOB 的标识。
        let p = f.page(10);
        put(p, 500, &transaction.to_le_bytes());
        put(p, 26, &(13u16 + 13).to_le_bytes());
        put(p, 513, &[12, 0, 0, 0, 0, 128, 0, 0, 0]);
        put(p, 522, &(sequence * per_page + line).to_le_bytes());
    }

    /// 没有登记的 BLOB 页,只有在有效的记录用到它时才补上。
    #[test]
    fn blob_pages_are_listed_only_when_used() {
        let with = |transaction: u32, line: u32| {
            let mut f = three();
            f.data_at(15, 128, 2, &[(0, BLOB), (0, BLOB)]);
            use_blob(&mut f, transaction, 2, line);
            f
        };
        let (mut new, rebuilt, _) = fixed(&with(5, 1));
        assert_eq!((rebuilt, long(new.page(6), START + 8)), (pages(128, 0, 1), 15));
        // 用它的记录没有提交;碰巧相同的数,那里没有 BLOB。
        untouched(&with(11, 1));
        untouched(&with(5, 2));
        // 指针页损坏时不必管它有没有用。
        let mut f = with(11, 1);
        f.page(6).fill(0);
        assert_eq!(long(fixed(&f).0.page(6), START + 8), 15);
    }

    /// 引擎认为早于文件头中某个编号的事务都已提交。补上的页中有这样的、撤销了的事务的记录时,要让引擎去看它的状态。
    #[test]
    fn undone_rows_do_not_come_back() {
        let oldest = |f: &Fake| long(&f.0, HDR_OLDEST);
        let mut f = three();
        f.header(15, 15);
        // 事务 4 和 7 撤销了,7 的记录与有效的记录在同一页上。
        for n in 1..15 {
            f.state(n, if n == 4 || n == 7 { 2 } else { 3 });
        }
        f.data_at(11, 128, 1, &[(5, 0), (7, 0)]);
        f.page(11)[1] = FULL;
        // 目录完好:不动。
        untouched(&f);
        let good = f.clone();
        put(f.page(6), START + 4, &[0; 4]);
        let (new, rebuilt, _) = fixed(&f);
        assert_eq!((rebuilt, oldest(&new)), (pages(128, 0, 1), 4));
        same_pointers(&new, &good);
        // 补上的页中没有这样的记录:文件头不动。
        let mut f = good.clone();
        put(f.page(7), START + 12, &[0; 4]);
        assert_eq!(oldest(&fixed(&f).0), 15);
        // 中间的事务状态读不出来,引擎也会读不出来:这一页不能补上,其余的照样补上。
        let mut f = good.clone();
        f.page(6).fill(0);
        f.header(9000, 0);
        put(f.page(0), 36, &9001u32.to_le_bytes());
        let (mut new, rebuilt, _) = fixed(&f);
        assert_eq!((&rebuilt, oldest(&new)), (&left(1, 0, 1), 9000));
        assert_eq!((long(new.page(6), START), long(new.page(6), START + 4)), (10, 0));
        assert_eq!(f.census().unknown, [(128, 1)].into());
    }

    /// 事务页是旧的内容时,别的表中完好的记录也会显得没有提交。这时不能让引擎去看它们的状态。
    #[test]
    fn the_header_is_kept_when_listed_rows_would_vanish() {
        let mut f = three();
        f.header(15, 0);
        for n in 1..15 {
            f.state(n, if n == 4 || n == 7 { 2 } else { 3 });
        }
        f.data_at(11, 128, 1, &[(5, 0), (7, 0)]);
        f.page(6).fill(0);
        let result = |f: &Fake| (fixed(f).1, long(&fixed(f).0 .0, HDR_OLDEST), f.census().unknown.get(&128).copied());
        assert_eq!(result(&f), (pages(128, 1, 0), 4, None));
        // 表 129 的目录完好,其中有事务 4 的记录;或者它是一条旧版本。
        let mut g = f.clone();
        g.data_at(14, 129, 0, &[(5, 0), (4, 0)]);
        assert_eq!(result(&g), (left(1, 0, 1), 15, Some(1)));
        assert_eq!(g.census().live[&129], 2);
        let mut g = f.clone();
        g.data_at(14, 129, 0, &[(16, 0), (4, 2)]);
        put(g.page(14), 504, &14u32.to_le_bytes());
        put(g.page(14), 508, &1u16.to_le_bytes());
        assert_eq!(result(&g), (left(1, 0, 1), 15, Some(1)));
        // 系统表。
        let mut g = f.clone();
        g.data_at(15, 6, 0, &[(4, 0)]);
        assert_eq!(result(&g), (left(1, 0, 1), 15, Some(1)));
    }

    /// 有不知道有没有提交的记录的页不补上,同一张表的其他页照样补上。
    #[test]
    fn pages_with_unknown_rows_are_left_out() {
        let mut f = three();
        f.page(6).fill(0);
        // 21 比文件头中最后一个更大。
        f.data_at(11, 128, 1, &[(5, 0), (21, 0), (21, 0)]);
        let (mut new, rebuilt, _) = fixed(&f);
        assert_eq!(rebuilt, left(1, 0, 1));
        assert_eq!((long(new.page(6), START), word(new.page(6), COUNT)), (10, 1));
        let c = f.census();
        assert_eq!((c.live[&128], c.unknown[&128]), (4, 2));
        // 只有这样的记录时,不能说有记录丢在那里。
        f.data_at(11, 128, 1, &[(21, 0)]);
        assert_eq!(fixed(&f).1, pages(128, 1, 0));
        assert_eq!((f.census().live[&128], f.census().unknown[&128]), (3, 1));
        // 目录完好时,没有登记的这样一页不是目录的损坏。
        let mut f = three();
        f.data_at(15, 128, 2, &[(21, 0)]);
        untouched(&f);
        assert_eq!((f.census().unlinked, f.census().unknown), (BTreeMap::new(), [(128, 1)].into()));
        // 那里还有在用的 BLOB。
        f.data_at(15, 128, 2, &[(0, BLOB), (21, 0)]);
        use_blob(&mut f, 5, 2, 0);
        assert_eq!(f.census().blobs_lost, [128].into());
    }

    /// 分不清哪一页正确时,只有那一个位置留空。内容完全相同的几页不必分清。
    #[test]
    fn only_the_place_of_rivals_stays_empty() {
        let mut f = three();
        f.page(6).fill(0);
        f.data_at(15, 128, 1, &[(5, 0), (5, 0)]);
        let (mut new, rebuilt, skipped) = fixed(&f);
        assert_eq!((rebuilt, skipped), (left(1, 0, 1), vec![]));
        assert_eq!((long(new.page(6), START), word(new.page(6), COUNT)), (10, 1));
        // 至少少了一条。
        assert_eq!(f.census().live[&128], 4);
        // 另一页没有有效的记录,就不是问题。
        f.data_at(15, 128, 1, &[(11, 0), (0, BLOB)]);
        same_pointers(&fixed(&f).0, &three());
        // 那里只有无法判断的记录时也一样,但要数出来。
        f.data_at(15, 128, 1, &[(21, 0), (21, 0)]);
        same_pointers(&fixed(&f).0, &three());
        assert_eq!((f.census().live[&128], f.census().unknown[&128]), (4, 2));
        let copy = f.page(11).to_vec();
        f.page(15).copy_from_slice(&copy);
        let (new, rebuilt, _) = fixed(&f);
        assert_eq!((rebuilt, f.census().live[&128]), (pages(128, 1, 0), 4));
        same_pointers(&new, &three());
    }

    #[test]
    fn empty_places_of_rebuilt_pages_are_counted() {
        let gaps = |f: &Fake| rebuild(&mut Cursor::new(f.0.clone()), &f.census()).unwrap().0[0].gaps;
        // 第一个指针页有两项,第二个的第四项才有。
        let mut f = three();
        f.page(6).fill(0);
        assert_eq!(gaps(&f), PER - 2);
        f.page(12).fill(0);
        f.page(8).fill(0);
        // 第二个指针页还在,其中清空了一项。
        assert_eq!(gaps(&f), PER - 2 + 1);
        f.data_at(15, 128, 2 * PER + 4, ROW);
        assert_eq!(gaps(&f), PER - 2 + 1 + 3);
        // 那里有数据页、但没有补上,不算。
        f.data_at(16, 128, 2 * PER + 2, &[(21, 0)]);
        assert_eq!(gaps(&f), PER - 2 + 1 + 2);
    }

    /// 指针页还在,其中的项清空了又没有补上。
    #[test]
    fn cleared_entries_are_counted() {
        let done = |f: &Fake| rebuild(&mut Cursor::new(f.0.clone()), &f.census()).unwrap().0[0].clone();
        let is = |slots, left, gaps| Rebuilt { relation: 128, pages: 0, slots, left, gaps };
        // 补上了的不算,本来就空着的也不算。
        let mut f = three();
        put(f.page(6), START, &[0; 4]);
        assert_eq!(done(&f), is(1, 0, 0));
        // 另一项的数据页清零了,或者指向同一张表的另一页。
        f.page(11).fill(0);
        assert_eq!(done(&f), is(2, 0, 1));
        put(f.page(6), START + 4, &12u32.to_le_bytes());
        assert_eq!(done(&f), is(2, 0, 1));
        // 那里有数据页、但没有补上,另外计数。
        f.data_at(15, 128, 1, &[(5, 0), (21, 0)]);
        assert_eq!(done(&f), is(2, 1, 0));
        // 那里的一页没有提交过的记录:不知道原来登记的是不是它。
        f.data_at(15, 128, 1, &[(11, 0)]);
        assert_eq!(done(&f), is(2, 0, 1));
        // 项数变小了,少了的几项中有一页读不出来。
        let mut f = three();
        f.data_at(15, 128, 2, ROW);
        put(f.page(6), START + 8, &15u32.to_le_bytes());
        put(f.page(6), COUNT, &1u16.to_le_bytes());
        f.page(11).fill(0);
        assert_eq!(done(&f), is(1, 0, 1));
    }

    /// BLOB 的位置给了别的页:补不回去,但要说明。那里的页有这个 BLOB 时,没有登记的一页只是中断的写入留下的。
    #[test]
    fn blobs_of_a_replaced_page_are_told() {
        let lost = |f: &Fake| f.census().blobs_lost;
        let mut f = three();
        f.data_at(15, 128, 1, &[(0, BLOB)]);
        assert_eq!(lost(&f), BTreeSet::new());
        use_blob(&mut f, 5, 1, 0);
        assert_eq!(lost(&f), [128].into());
        untouched(&f);
        f.data_at(11, 128, 1, &[(0, BLOB), (5, 0)]);
        f.page(11)[1] = FULL;
        assert_eq!(lost(&f), BTreeSet::new());
        untouched(&f);
    }

    /// 同一位置的两页,一页有有效的记录,另一页有在用的 BLOB:哪一页都可能是对的。
    #[test]
    fn rows_do_not_win_over_blobs_in_use() {
        let mut f = three();
        put(f.page(6), START + 4, &[0; 4]);
        f.data_at(15, 128, 1, &[(0, BLOB)]);
        assert_eq!(fixed(&f).1, pages(128, 0, 1));
        use_blob(&mut f, 5, 1, 0);
        let (new, rebuilt, _) = fixed(&f);
        assert!(new.0 == f.0 && rebuilt == left(0, 0, 1), "{rebuilt:?}");
        assert_eq!(f.census().blobs_lost, [128].into());
        // 有记录的一页也有这个 BLOB:另一页是中断的写入留下的。
        f.data_at(11, 128, 1, &[(0, BLOB), (5, 0)]);
        let (mut new, rebuilt, _) = fixed(&f);
        assert_eq!((rebuilt, long(new.page(6), START + 4)), (pages(128, 0, 1), 11));
    }

    #[test]
    fn garbage_is_survived() {
        for n in [0u8, 1, 0x7f, 0xff] {
            for page in 0..24 {
                for keep in [0, 1, 32] {
                    let mut f = three();
                    f.page(page)[keep..].fill(n);
                    let census = f.census();
                    rebuild(&mut Cursor::new(f.0.clone()), &census).unwrap();
                }
            }
        }
    }
}
