//! 样本数据库。内容完全由 `FixtureOpts` 决定,不含时间和随机数。

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use fbrepair::fb::{
    db::{attach, create, AttachOpts, Db, Value},
    FbError,
};
use sha2::{Digest, Sha256};
use Value::{Bytes, Double, Int, Null};

use super::{engine, open, SYSDBA};

pub struct FixtureOpts {
    /// `ORDERS` 的行数,其他表按比例。
    pub rows: u32,
    pub page_size: u16,
    /// 方言 1 没有带引号的标识符:`"Order Line"` 改名为 `ORDER_LINE`。
    pub dialect: u8,
    pub owner: String,
    /// 在数据库旁边建一个手动影子文件 `DATA.SHD`。
    pub shadow: bool,
    pub forced_writes: bool,
}

impl Default for FixtureOpts {
    fn default() -> Self {
        FixtureOpts { rows: 5000, page_size: 4096, dialect: 3, owner: "SYSDBA".into(), shadow: false, forced_writes: true }
    }
}

pub type RowHash = [u8; 32];

pub struct Fixture {
    pub path: PathBuf,
    /// 表 → 主键 → 行哈希,见 [`Table::read`]。
    pub expected: BTreeMap<String, BTreeMap<i64, RowHash>>,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE CUSTOMERS (ID INTEGER NOT NULL CONSTRAINT PK_CUSTOMERS PRIMARY KEY, \
     NAME VARCHAR(40) CHARACTER SET WIN1252 NOT NULL, CITY VARCHAR(30) CHARACTER SET WIN1252, \
     BALANCE NUMERIC(15,2), CREATED DATE)",
    "CREATE TABLE PRODUCTS (CODE CHAR(8) NOT NULL CONSTRAINT PK_PRODUCTS PRIMARY KEY, \
     NAME VARCHAR(40) CHARACTER SET WIN1252, PRICE NUMERIC(9,2) NOT NULL)",
    "CREATE TABLE ORDERS (ID INTEGER NOT NULL CONSTRAINT PK_ORDERS PRIMARY KEY, \
     CUSTOMER_ID INTEGER NOT NULL CONSTRAINT FK_ORDERS_CUSTOMER REFERENCES CUSTOMERS, \
     PRODUCT_CODE CHAR(8) NOT NULL CONSTRAINT FK_ORDERS_PRODUCT REFERENCES PRODUCTS, \
     QTY INTEGER NOT NULL CONSTRAINT CK_ORDERS_QTY CHECK (QTY > 0), PRICE NUMERIC(9,2) NOT NULL, \
     TOTAL COMPUTED BY (QTY * PRICE), ORDERED TIMESTAMP, NOTES BLOB SUB_TYPE TEXT CHARACTER SET WIN1252)",
    "CREATE DESCENDING INDEX IX_ORDERS_ORDERED ON ORDERS (ORDERED)",
    // 列名含空格、小写,以及保留字。
    "CREATE TABLE \"Order Line\" (\"Line Id\" INTEGER NOT NULL CONSTRAINT PK_ORDER_LINE PRIMARY KEY, \
     \"ORDER\" INTEGER NOT NULL, DISCOUNT DOUBLE PRECISION, REMARK VARCHAR(60) CHARACTER SET WIN1252)",
    // 没有主键,且有重复行。
    "CREATE TABLE AUDIT_LOG (SOURCE VARCHAR(31), EVENT VARCHAR(40) CHARACTER SET WIN1252)",
    "CREATE GENERATOR GEN_ORDERS",
    "CREATE TRIGGER ORDERS_BI FOR ORDERS BEFORE INSERT AS \
     BEGIN IF (NEW.ID IS NULL) THEN NEW.ID = GEN_ID(GEN_ORDERS, 1); END",
    "CREATE VIEW ORDER_VIEW AS SELECT O.ID, C.NAME, O.TOTAL FROM ORDERS O JOIN CUSTOMERS C ON C.ID = O.CUSTOMER_ID",
    "CREATE PROCEDURE ORDER_COUNT (CUSTOMER INTEGER) RETURNS (N INTEGER) AS \
     BEGIN SELECT COUNT(*) FROM ORDERS WHERE CUSTOMER_ID = :CUSTOMER INTO :N; SUSPEND; END",
];

/// 最后才建,所以只有最后插入的 [`AUDITED`] 行 `ORDERS` 留下了记录。之后每插入一行 `ORDERS` 都会多一行
/// `AUDIT_LOG`,可以据此发现触发器在不该执行时执行了。
const AUDIT_TRIGGER: &str = "CREATE TRIGGER ORDERS_AI FOR ORDERS AFTER INSERT AS \
     BEGIN INSERT INTO AUDIT_LOG VALUES ('ORDERS', 'insert'); END";
const AUDITED: u32 = 5;
const AUDIT_ROWS: u32 = 300;

/// 产品主键,如 `K1A2B3C4`。没有连续相同的字符,所以在数据页中不会被压缩。
const CODE: &str = "'K' || SUBSTRING(S FROM 1 FOR 1) || 'A' || SUBSTRING(S FROM 2 FOR 1) || \
     'B' || SUBSTRING(S FROM 3 FOR 1) || 'C' || SUBSTRING(S FROM 4 FOR 1)";

/// 在 `dir` 中新建 `DATA.FDB`。编号最大的客户和产品没有被任何订单引用。
pub fn build(dir: &Path, opts: FixtureOpts) -> Fixture {
    let path = dir.join("DATA.FDB");
    let name = path.to_str().unwrap();
    let sql = |s: &str| if opts.dialect == 1 { unquote(s) } else { s.to_owned() };
    let db = create(&engine().1, name, &opts.owner, opts.page_size, opts.dialect).unwrap();
    for s in SCHEMA {
        db.exec(&sql(s)).unwrap_or_else(|e| panic!("{s}\n{e}"));
    }

    let orders = opts.rows.max(AUDITED + 1);
    let customers = (orders / 5).max(2);
    let products = (orders / 10).clamp(2, 10_000);
    // 每张表一个事务。参数是含重音的文本。
    let load = |count: u32, body: &str, params: &[Value]| {
        let block = format!(
            "EXECUTE BLOCK (A VARCHAR(20) CHARACTER SET WIN1252 = ?, B VARCHAR(20) CHARACTER SET WIN1252 = ?, \
             BIG VARCHAR(32000) CHARACTER SET WIN1252 = ?) AS \
             DECLARE I INTEGER = 0; DECLARE S VARCHAR(10); DECLARE NOTE VARCHAR(32000) CHARACTER SET WIN1252; \
             BEGIN WHILE (I < {count}) DO BEGIN {body} I = I + 1; END END"
        );
        db.query(&sql(&block), params).unwrap_or_else(|e| panic!("{block}\n{e}"));
    };
    let words = |a: &[u8], b: &[u8]| [Bytes(a.to_vec()), Bytes(b.to_vec()), Null];
    load(
        customers,
        "INSERT INTO CUSTOMERS VALUES (:I + 1, :A || ' ' || (:I + 1), \
         CASE WHEN MOD(:I, 7) = 3 THEN NULL ELSE :B END, MOD(:I * 7919, 200000) / 100.00 - 500, \
         CAST('2019-03-05' AS DATE) + MOD(:I, 900));",
        &words(b"Ren\xe9e Lef\xe8vre", b"Orl\xe9ans"),
    );
    load(
        products,
        &format!(
            "S = LPAD(I, 4, '0'); INSERT INTO PRODUCTS VALUES ({}, :A || ' ' || :I, MOD(:I * 37, 10000) / 100.00);",
            CODE.replace("(S ", "(:S ")
        ),
        &words(b"Caf\xe9 cr\xe8me", b""),
    );
    let order = |first: u32| {
        format!(
            "S = LPAD(MOD(I + {first}, {}), 4, '0'); \
             NOTE = CASE WHEN I + {first} = {} THEN BIG WHEN MOD(I, 3) = 0 THEN NULL \
               WHEN MOD(I, 40) = 7 THEN RPAD(A, 1200, I || ' ' || B) ELSE A || ' ' || I || ' ' || B END; \
             INSERT INTO ORDERS (CUSTOMER_ID, PRODUCT_CODE, QTY, PRICE, ORDERED, NOTES) VALUES \
             (1 + MOD(:I + {first}, {}), {}, 1 + MOD(:I, 9), MOD(:I * 37, 10000) / 100.00, \
             CAST('2020-01-01 08:30:00' AS TIMESTAMP) + MOD(:I, 2000), :NOTE);",
            products - 1,
            orders / 2,
            customers - 1,
            CODE.replace("(S ", "(:S ")
        )
    };
    let mut notes = words(b"Livr\xe9 \xe0 No\xebl,", b"\x80 pay\xe9");
    // 占用多个页的 BLOB。
    notes[2] = Bytes(big_note(opts.page_size));
    load(orders - AUDITED, &order(0), &notes);
    load(
        orders / 2,
        "INSERT INTO \"Order Line\" VALUES (:I + 1, 1 + MOD(:I * 7, 1000), \
         CASE WHEN MOD(:I, 5) = 0 THEN NULL ELSE MOD(:I, 90) / 8.0e0 END, :A || ' n' || :B || ' ' || :I);",
        &words(b"Pi\xe8ce", b"\xb0"),
    );
    load(
        AUDIT_ROWS - AUDITED,
        "INSERT INTO AUDIT_LOG VALUES ('IMPORT', :A || ' ' || MOD(:I, 7));",
        &words(b"lot import\xe9 n\xb0", b""),
    );
    db.exec(AUDIT_TRIGGER).unwrap();
    load(AUDITED, &order(orders - AUDITED), &notes);
    if opts.shadow {
        db.exec(&format!("CREATE SHADOW 1 MANUAL '{}'", path.with_extension("SHD").display())).unwrap();
    }
    db.close().unwrap();
    if !opts.forced_writes {
        clear_forced_writes(&path);
    }

    let db = open(name);
    let expected = tables(&db)
        .into_iter()
        .map(|t| {
            let rows = t.read(&db).unwrap();
            let count = rows.len();
            let by_key: BTreeMap<_, _> = rows.into_iter().collect();
            assert_eq!(by_key.len(), count, "{} 的主键重复", t.name);
            (t.name, by_key)
        })
        .collect();
    db.close().unwrap();
    Fixture { path, expected }
}

/// 大于一页的文本,各处内容不同,所以少一段或顺序不对都能发现。
pub fn big_note(page_size: u16) -> Vec<u8> {
    let len = (2 * usize::from(page_size) + 100).min(32000);
    (0..).flat_map(|i| format!("\u{e9}{i};").chars().map(|c| c as u8).collect::<Vec<_>>()).take(len).collect()
}

fn unquote(sql: &str) -> String {
    sql.replace("\"Order Line\"", "ORDER_LINE").replace("\"Line Id\"", "LINE_ID").replace("\"ORDER\"", "ORDER_ID")
}

/// 文件头的标志(偏移 42)中,0x2 是强制写入。
fn clear_forced_writes(path: &Path) {
    let mut f = OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut flags = [0u8; 2];
    f.seek(SeekFrom::Start(42)).unwrap();
    f.read_exact(&mut flags).unwrap();
    flags[0] &= !2;
    f.seek(SeekFrom::Start(42)).unwrap();
    f.write_all(&flags).unwrap();
}

/// 真实数据库中常见的各种定义,以及删过表、改过字段的历史。
const RICH: &[&str] = &[
    "CREATE DOMAIN D_NAME AS VARCHAR(20) DEFAULT 'x' NOT NULL CHECK (VALUE <> 'bad')",
    "CREATE DOMAIN D_NUM AS NUMERIC(15,2) DEFAULT 0",
    "CREATE EXCEPTION E_STOP 'stop'",
    "CREATE ROLE R_CASH", "CREATE ROLE R_BOSS",
    "CREATE GENERATOR G1", "SET GENERATOR G1 TO 123456", "CREATE GENERATOR G2", "SET GENERATOR G2 TO -5",
    "CREATE TABLE GONE (ID INTEGER NOT NULL PRIMARY KEY, V INTEGER CHECK (V > 0))",
    "CREATE TABLE A (ID INTEGER NOT NULL PRIMARY KEY, N D_NAME, M D_NUM, U INTEGER NOT NULL UNIQUE, C INTEGER CHECK (C > 0), C2 INTEGER DEFAULT 7 NOT NULL CHECK (C2 < 100), ARR INTEGER [1:5], B BLOB SUB_TYPE 1, X COMPUTED BY (ID * 2))",
    "CREATE TABLE B (ID INTEGER NOT NULL PRIMARY KEY, A_ID INTEGER REFERENCES A ON DELETE CASCADE ON UPDATE CASCADE, A2 INTEGER, CONSTRAINT FK2 FOREIGN KEY (A2) REFERENCES A ON DELETE SET NULL)",
    "CREATE TABLE NOKEY (S VARCHAR(10), T VARCHAR(10))",
    "CREATE GLOBAL TEMPORARY TABLE TMP1 (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(5) DEFAULT 'q') ON COMMIT DELETE ROWS",
    "CREATE INDEX IX_EXPR ON A COMPUTED BY (UPPER(N))",
    "CREATE UNIQUE DESCENDING INDEX IX_UD ON A (U, C)",
    "CREATE INDEX IX_OFF ON B (A2)", "ALTER INDEX IX_OFF INACTIVE",
    "CREATE VIEW V1 (K, NN) AS SELECT ID, N FROM A WHERE C > 5 WITH CHECK OPTION",
    "CREATE VIEW V2 AS SELECT K FROM V1",
    "CREATE PROCEDURE P1 (I INTEGER, J INTEGER = 5) RETURNS (R INTEGER) AS BEGIN R = I + J; SUSPEND; END",
    "CREATE PROCEDURE P2 AS DECLARE Z INTEGER; BEGIN SELECT R FROM P1(1) INTO :Z; IF (Z > 1000) THEN EXCEPTION E_STOP; END",
    "CREATE TRIGGER T_A FOR A BEFORE INSERT OR UPDATE POSITION 3 AS BEGIN IF (NEW.ID IS NULL) THEN NEW.ID = GEN_ID(G1, 1); END",
    "CREATE TRIGGER T_OFF FOR A INACTIVE AFTER DELETE AS BEGIN END",
    "CREATE TRIGGER T_DB ON CONNECT AS BEGIN IF (1 = 0) THEN EXCEPTION E_STOP; END",
    "DECLARE EXTERNAL FUNCTION LOWER2 CSTRING(80) RETURNS CSTRING(80) FREE_IT ENTRY_POINT 'IB_UDF_lower' MODULE_NAME 'ib_udf'",
    "DECLARE EXTERNAL FUNCTION LPAD2 CSTRING(80), INTEGER, CSTRING(1) RETURNS CSTRING(80) FREE_IT ENTRY_POINT 'IB_UDF_lpad' MODULE_NAME 'ib_udf'",
    "GRANT SELECT ON A TO PUBLIC",
    "GRANT SELECT, INSERT, UPDATE (N, M) ON A TO CASHIER WITH GRANT OPTION",
    "GRANT ALL ON B TO ROLE R_CASH", "GRANT R_CASH TO CASHIER WITH ADMIN OPTION", "GRANT EXECUTE ON PROCEDURE P1 TO PROCEDURE P2",
    "GRANT EXECUTE ON PROCEDURE P1 TO CASHIER", "GRANT SELECT ON A TO VIEW V1", "GRANT INSERT ON B TO TRIGGER T_A", "GRANT SELECT ON V1 TO PUBLIC",
    "GRANT REFERENCES (ID) ON A TO CASHIER", "GRANT SELECT ON GONE TO CASHIER",
    "COMMENT ON TABLE A IS 'table a'",
    "INSERT INTO A (ID, N, U, C) VALUES (1, 'one', 1, 6)", "INSERT INTO A (ID, N, U, C) VALUES (2, 'two', 2, 7)",
    "INSERT INTO B VALUES (1, 1, 2)", "INSERT INTO NOKEY VALUES ('a', 'b')", "INSERT INTO NOKEY VALUES ('c', 'd')",
    "DROP TABLE GONE",
    "ALTER TABLE NOKEY ADD LATER INTEGER DEFAULT 3 NOT NULL", "ALTER TABLE B ADD D2 D_NAME", "ALTER TABLE NOKEY ALTER LATER TO LATER2",
    "ALTER TABLE NOKEY DROP T", "INSERT INTO NOKEY VALUES ('e', 9)",
];

/// 在 `dir` 中新建有这些定义的 `DATA.FDB`,其中有另一个用户的表和过程。
pub fn rich(dialect: u8, dir: &Path) {
    let path = dir.join("DATA.FDB");
    let path = path.to_str().unwrap();
    let run = |db: Db, statements: &[&str]| {
        for sql in statements {
            db.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        db.close().unwrap();
    };
    run(create(&engine().1, path, "SYSDBA", 4096, dialect).unwrap(), RICH);
    // 另一个用户的表和过程。
    let bob = AttachOpts { user: "BOB", ..SYSDBA };
    let own = [
        "CREATE TABLE BOBS (ID INTEGER NOT NULL PRIMARY KEY, V INTEGER DEFAULT 1)",
        "GRANT SELECT ON BOBS TO ALICE",
        "CREATE PROCEDURE BP AS BEGIN END",
        "GRANT EXECUTE ON PROCEDURE BP TO ALICE",
    ];
    run(attach(&engine().1, path, &bob).unwrap(), &own);
}

/// 一张用户表,以及读取它需要的信息。
pub struct Table {
    pub name: String,
    /// `RDB$RELATION_ID`
    pub id: u16,
    /// 可以直接写进 SQL 的名字。
    pub ident: String,
    /// 实际存储的列(不含计算列)。
    columns: Vec<Column>,
}

struct Column {
    ident: String,
    blob: bool,
    primary_key: bool,
}

/// 全部用户表,不含视图。
pub fn tables(db: &Db) -> Vec<Table> {
    let quoted = db.dialect().unwrap() == 3;
    let ident = |name: &str| if quoted { format!("\"{}\"", name.replace('"', "\"\"")) } else { name.to_owned() };
    let text = |v: &Value| match v {
        Bytes(b) => String::from_utf8(b.clone()).unwrap(),
        other => panic!("{other:?}"),
    };
    let relations = "SELECT TRIM(RDB$RELATION_NAME), RDB$RELATION_ID FROM RDB$RELATIONS \
                     WHERE RDB$SYSTEM_FLAG = 0 AND RDB$VIEW_BLR IS NULL ORDER BY 1";
    let columns = "SELECT TRIM(F.RDB$FIELD_NAME), T.RDB$FIELD_TYPE, \
                   (SELECT COUNT(*) FROM RDB$RELATION_CONSTRAINTS C JOIN RDB$INDEX_SEGMENTS S \
                    ON S.RDB$INDEX_NAME = C.RDB$INDEX_NAME WHERE C.RDB$RELATION_NAME = F.RDB$RELATION_NAME \
                    AND C.RDB$CONSTRAINT_TYPE = 'PRIMARY KEY' AND S.RDB$FIELD_NAME = F.RDB$FIELD_NAME) \
                   FROM RDB$RELATION_FIELDS F JOIN RDB$FIELDS T ON T.RDB$FIELD_NAME = F.RDB$FIELD_SOURCE \
                   WHERE F.RDB$RELATION_NAME = ? AND T.RDB$COMPUTED_BLR IS NULL ORDER BY F.RDB$FIELD_POSITION";
    db.query(relations, &[])
        .unwrap()
        .iter()
        .map(|row| {
            let name = text(&row[0]);
            let Int(id) = row[1] else { panic!("{row:?}") };
            let columns = db
                .query(columns, &row[..1])
                .unwrap()
                .iter()
                .map(|c| Column { ident: ident(&text(&c[0])), blob: c[1] == Int(261), primary_key: c[2] != Int(0) })
                .collect();
            Table { ident: ident(&name), name, id: id.try_into().unwrap(), columns }
        })
        .collect()
}

impl Table {
    fn select(&self) -> String {
        let columns: Vec<_> = self.columns.iter().map(|c| c.ident.as_str()).collect();
        format!("SELECT {} FROM {}", columns.join(", "), self.ident)
    }

    pub fn has_blobs(&self) -> bool {
        self.columns.iter().any(|c| c.blob)
    }

    pub fn has_primary_key(&self) -> bool {
        self.columns.iter().any(|c| c.primary_key)
    }

    /// 顺序读取整张表,返回主键和行哈希。没有主键的表以存储顺序的序号(从 0 开始)代替主键。
    pub fn read(&self, db: &Db) -> Result<Vec<(i64, RowHash)>, FbError> {
        let rows = self.read_raw(db)?;
        rows.iter().enumerate().map(|(i, row)| Ok((self.key(row).unwrap_or(i as i64), self.hash(db, row)?))).collect()
    }

    /// 顺序读取整张表的各存储列。
    pub fn read_raw(&self, db: &Db) -> Result<Vec<Vec<Value>>, FbError> {
        db.query(&self.select(), &[])
    }

    /// 各行除了 BLOB 以外的内容,以及整行的内容。后者在有 BLOB 读不出来时为 None。
    pub fn read_apart(&self, db: &Db) -> Result<Vec<(String, Option<RowHash>)>, FbError> {
        let rest = |row: &[Value]| format!("{:?}", self.columns.iter().zip(row).filter(|c| !c.0.blob).map(|c| c.1).collect::<Vec<_>>());
        Ok(self.read_raw(db)?.iter().map(|row| (rest(row), self.hash(db, row).ok())).collect())
    }

    /// 以 `RDB$DB_KEY` 读取一条记录。
    pub fn read_by_db_key(&self, db: &Db, key: [u8; 8]) -> Result<Option<Vec<Value>>, FbError> {
        let sql = format!("{} WHERE RDB$DB_KEY = ?", self.select());
        let mut rows = db.query(&sql, &[Bytes(key.to_vec())])?;
        assert!(rows.len() <= 1, "一个 DB_KEY 读出多行");
        Ok(rows.pop())
    }

    /// 整数主键的值;8 字节文本主键按大端整数。没有主键时为 `None`。
    pub fn key(&self, row: &[Value]) -> Option<i64> {
        let at = self.columns.iter().position(|c| c.primary_key)?;
        Some(match &row[at] {
            Int(n) => *n,
            Bytes(b) => i64::from_be_bytes(b[..].try_into().unwrap()),
            other => panic!("{other:?}"),
        })
    }

    /// 一行中各 BLOB 的标识。
    pub fn blob_ids(&self, row: &[Value]) -> Vec<i64> {
        let blobs = self.columns.iter().zip(row).filter(|(c, _)| c.blob);
        blobs.filter_map(|(_, v)| if let Int(id) = v { Some(*id) } else { None }).collect()
    }

    /// 覆盖每个存储列的原始字节和空值标志。BLOB 用内容,不用标识:标识在另一个数据库中会不同。
    pub fn hash(&self, db: &Db, row: &[Value]) -> Result<RowHash, FbError> {
        let mut hasher = Sha256::new();
        for (column, value) in self.columns.iter().zip(row) {
            let content = match value {
                Int(id) if column.blob => Bytes(db.read_blob(*id)?),
                other => other.clone(),
            };
            let (kind, bytes) = match content {
                Null => (0u8, Vec::new()),
                Int(n) => (1, n.to_le_bytes().to_vec()),
                Double(f) => (2, f.to_bits().to_le_bytes().to_vec()),
                Bytes(b) => (3, b),
            };
            hasher.update([kind]);
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        Ok(hasher.finalize().into())
    }
}

/// 指针页损坏的样本,`page_size` 是页大小:表 P(编号 128)有三个指针页,Q 的结构与它相同,B 有只存放 BLOB 的页。
pub fn directories(path: &Path, page_size: u16) {
    let db = create(&engine().1, path.to_str().unwrap(), "SYSDBA", page_size, 3).unwrap();
    let ps = u32::from(page_size);
    let columns = "(ID INTEGER, S VARCHAR(8000), N BLOB SUB_TYPE TEXT)";
    let fill = |table: &str, rows: u32, text: u32, note: &str| {
        format!(
            "EXECUTE BLOCK AS DECLARE I INTEGER = 0; BEGIN WHILE (I < {rows}) DO BEGIN \
             INSERT INTO {table} VALUES (:I, LPAD('', {text}, 'row ' || :I || ' '), {note}); I = I + 1; END END"
        )
    };
    let small = "CASE WHEN MOD(:I, 9) = 0 THEN 'note ' || :I END";
    let slots = (ps - 32) * 8 / 34;
    for sql in [
        &format!("CREATE TABLE P {columns}"),
        &format!("CREATE TABLE Q {columns}"),
        &format!("CREATE TABLE B {columns}"),
        "CREATE TABLE K (ID INTEGER)",
        // 每页两条记录。
        &fill("P", slots * 4 + 200, ps * 2 / 5, small),
        &fill("Q", 60, ps * 2 / 5, small),
        // 记录和它的 BLOB 放不进同一页。
        &fill("B", 60, ps / 3, &format!("LPAD('', {}, 'blob ' || :I || ' ')", ps * 7 / 10)),
    ] {
        db.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.close().unwrap();
}
