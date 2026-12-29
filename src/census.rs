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
    rawpage::{data_page, each_page, page_has_shadow, primary_rows, unpack, PAGE_TYPE_DATA, RECORD_HEADER_LEN},
};

const PAGE_TYPE_PIP: u8 = 2;
const PAGE_TYPE_TIP: u8 = 3;
const PAGE_TYPE_POINTER: u8 = 4;
/// 文件头中的位置:`RDB$PAGES` 的第一个指针页、最早的未了结事务、最后一个事务。
const HDR_PAGES: usize = 20;
const HDR_OLDEST: usize = 28;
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
/// 事务页中每个事务 2 位,这个值表示已提交。
const COMMITTED: u8 = 3;

/// 一条记录的主体(不是旧版本)是否有效。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    Live,
    /// 写入它的事务没有提交。
    Pending,
    /// 带有删除标志,或者所在的页已经释放。
    Gone,
}

/// 判断记录是否有效需要的信息:事务的状态和已经释放的页。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct View {
    page_size: u16,
    oldest: u32,
    last: u32,
    /// `tips` 中第一页的序号。
    first_tip: u32,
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
            return Ok(View { page_size, ..View::default() });
        }
        let (oldest, last) = (long(&page, HDR_OLDEST), long(&page, HDR_LAST));
        let mut places = tip_places(f, long(&page, HDR_PAGES), page_size)?;
        let per_page = (u32::from(page_size) - BITS_START as u32) * 4;
        let mut view = View { page_size, oldest, last, first_tip: oldest / per_page, tips: Vec::new() };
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
                // 更早的不保存:其中的事务都已了结。
                if let Some(index) = s.checked_sub(view.first_tip).map(|i| i as usize) {
                    if index >= view.tips.len() {
                        view.tips.try_reserve(index + 1 - view.tips.len()).map_err(out_of_memory)?;
                        view.tips.resize(index + 1, Vec::new());
                    }
                    let mut bits = Vec::new();
                    bits.try_reserve_exact(page.len() - BITS_START).map_err(out_of_memory)?;
                    bits.extend_from_slice(&page[BITS_START..]);
                    view.tips[index] = bits;
                }
            }
            sequence = places.range(s + 1..).next().map(|p| *p.0);
        }
        Ok(view)
    }

    /// 事务的状态一个也读不出来。
    pub fn is_blind(&self) -> bool {
        self.tips.iter().all(Vec::is_empty)
    }

    /// 事务是否已提交。不能确定时算作已提交:宁可多报丢失,不能少报。
    fn committed(&self, transaction: u32) -> bool {
        // 文件头中是最后一个已经分配的编号,它自己的状态在事务页中。比它更大的编号,说明文件头是旧的。
        if transaction < self.oldest || transaction > self.last || transaction == 0 {
            return true;
        }
        let per_page = (u32::from(self.page_size) - BITS_START as u32) * 4;
        let (tip, n) = (transaction / per_page - self.first_tip, transaction % per_page);
        match self.tips.get(tip as usize).filter(|t| !t.is_empty()) {
            Some(bits) => bits[n as usize / 4] >> (n % 4 * 2) & 3 == COMMITTED,
            None => true,
        }
    }

    /// 一页上某表的候选记录号和各自是否有效,升序。`page` 必须是一整页;`released` 表示这一页已经释放。
    pub fn records_on(&self, page: &[u8], relation: u16, released: bool, mut each: impl FnMut(u64, Fate)) {
        primary_rows(page, relation, |record, offset| {
            let fate = if released || word(page, offset + 10) & DELETED != 0 {
                Fate::Gone
            } else if self.committed(long(page, offset)) {
                Fate::Live
            } else {
                Fate::Pending
            };
            each(record, fate);
        });
    }

    pub fn write_to(&self, out: &mut impl Write) -> io::Result<()> {
        for n in [self.page_size.into(), self.oldest, self.last, self.first_tip, self.tips.len() as u32] {
            out.write_all(&n.to_le_bytes())?;
        }
        for tip in &self.tips {
            out.write_all(&(tip.len() as u32).to_le_bytes())?;
            out.write_all(tip)?;
        }
        Ok(())
    }

    pub fn read_from(from: &mut impl Read) -> io::Result<View> {
        let mut number = || {
            let mut b = [0; 4];
            from.read_exact(&mut b).map(|()| u32::from_le_bytes(b))
        };
        let (page_size, oldest, last, first_tip, count) = (number()? as u16, number()?, number()?, number()?, number()?);
        let mut tips = Vec::new();
        for _ in 0..count {
            let mut len = [0; 4];
            from.read_exact(&mut len)?;
            let mut tip = vec![0; u32::from_le_bytes(len) as usize];
            from.read_exact(&mut tip)?;
            tips.push(tip);
        }
        Ok(View { page_size, oldest, last, first_tip, tips })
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

/// 整个文件的清点结果,按表号。
#[derive(Debug, Default, PartialEq)]
pub struct Census {
    /// 有影子文件。此时没有清点。
    pub shadow: bool,
    /// 有效的记录数。没有损坏时不会多于引擎看到的:没有提交的修改和删除只会使它变少。
    pub live: BTreeMap<u16, u64>,
    /// 没有提交的记录数。
    pub pending: BTreeMap<u16, u64>,
    /// 没能清点的原因。
    pub failed: Option<&'static str>,
}

/// 扫描一次文件:查看有没有影子文件,同时清点各表的记录。内存不足时只是不清点。
pub fn census(f: &mut (impl Read + Seek), page_size: u16) -> io::Result<Census> {
    let mut census = Census::default();
    let state = View::read(f, page_size).and_then(|v| Ok((v, Released::read(f, page_size)?)));
    let mut state = match state {
        Ok(state) if state.0.is_blind() => {
            census.failed = Some("事务页都读不出来");
            None
        }
        Ok(state) => Some(state),
        Err(e) if e.kind() == io::ErrorKind::OutOfMemory => None,
        Err(e) => return Err(e),
    };
    let mut lost_memory = state.is_none() && census.failed.is_none();
    each_page(f, page_size, |number, page| {
        if page_has_shadow(page) {
            census.shadow = true;
            return Ok(false);
        }
        if let Some((view, released)) = &mut state {
            if released.see(page).is_err() {
                lost_memory = true;
                state = None;
            } else if let Some(p) = data_page(page, number).filter(|_| !released.free.contains(number)) {
                census.count(view, page, p.relation);
            }
        }
        Ok(true)
    })?;
    if let Some((view, released)) = &mut state {
        // 标为空闲、却仍在使用的页,扫描时还不能确定。正常的库没有这样的页。
        released.finish();
        let mut page = vec![0; page_size.into()];
        for &(relation, number) in &released.used {
            if read_page(f, number, &mut page)? && page[0] == PAGE_TYPE_DATA {
                census.count(view, &page, relation);
            }
        }
    }
    if lost_memory {
        census = Census { shadow: census.shadow, failed: Some("内存不足"), ..Census::default() };
    }
    Ok(census)
}

impl Census {
    fn count(&mut self, view: &View, page: &[u8], relation: u16) {
        let (mut live, mut pending) = (0, 0);
        view.records_on(page, relation, false, |_, fate| match fate {
            Fate::Live => live += 1,
            Fate::Pending => pending += 1,
            Fate::Gone => {}
        });
        for (map, n) in [(&mut self.live, live), (&mut self.pending, pending)] {
            if n > 0 {
                *map.entry(relation).or_default() += n;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PS: usize = 1024;
    const PER_TIP: u32 = (PS as u32 - 20) * 4;

    fn put(p: &mut [u8], at: usize, bytes: &[u8]) {
        p[at..at + bytes.len()].copy_from_slice(bytes);
    }

    struct Fake(Vec<u8>);

    impl Fake {
        /// 第 0 页文件头,1 空闲页清单,2 是 `RDB$PAGES` 的指针页,3 是它的数据页,4、5 是事务页,6 是表 128 的指针页。
        fn new(oldest: u32, last: u32, pages: usize) -> Fake {
            let mut f = Fake(vec![0; pages * PS]);
            f.page(0)[0] = 1;
            for (at, n) in [(HDR_PAGES, 2), (HDR_OLDEST, oldest), (HDR_LAST, last)] {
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
        let mut f = Fake::new(10, 20, 10);
        // 3 已提交;0、1、2 是没有结束、两阶段提交未定、已撤销。
        for (transaction, state) in [(10, 3), (11, 0), (12, 1), (13, 2), (20, 3)] {
            f.state(transaction, state);
        }
        // 5 早于最早的未了结事务;21 晚于文件头中的最后一个。
        f.data(8, 128, &[(5, 0), (10, 0), (11, 0), (12, 0), (13, 0), (20, 0), (21, 0)]);
        assert_eq!(f.counts(), (4, 3));
        // 最后一个事务正好没有提交:它的状态在事务页中,不能当作文件头是旧的。
        let mut f = Fake::new(10, 20, 10);
        f.data(8, 128, &[(20, 0)]);
        assert_eq!(f.counts(), (0, 1));
        // 已删除的和旧版本不算。
        f.data(8, 128, &[(5, 0), (5, 1), (5, 2), (5, 4), (5, 16)]);
        assert_eq!(f.counts(), (1, 0));
    }

    #[test]
    fn transaction_pages_are_found_by_sequence() {
        let mut f = Fake::new(PER_TIP + 3, PER_TIP + 9, 10);
        f.state(PER_TIP + 3, 3);
        f.data(8, 128, &[(PER_TIP + 3, 0), (PER_TIP + 4, 0)]);
        assert_eq!(f.counts(), (1, 1));
        // 第二页读不出来:只要还有别的能读,其中的事务就当作已提交。
        put(f.page(0), HDR_OLDEST, &4u32.to_le_bytes());
        f.page(5)[0] = 0;
        assert_eq!(f.counts(), (2, 0));
        // 一页都读不出来:做不了判断,不能把正常的库说成有丢失。
        f.page(4)[0] = 0;
        let c = f.census();
        assert!(c.failed.is_some() && c.live.is_empty() && c.pending.is_empty());
    }

    #[test]
    fn released_pages_are_ignored_unless_still_in_use() {
        let mut f = Fake::new(10, 20, 10);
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
    fn view_survives_saving() {
        let mut f = Fake::new(10, PER_TIP + 20, 10);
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
