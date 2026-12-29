//! Firebird 2.5.8 的常量,取自 `consts_pub.h`、`iberror.h` 和 `sqlda_pub.h`。

pub const ISC_ARG_END: isize = 0;
pub const ISC_ARG_GDS: isize = 1;
pub const ISC_ARG_CSTRING: isize = 3;

pub const ISC_BUG_CHECK: i32 = 335544333;
/// 读写错误,包括磁盘写满。
pub const ISC_IO_ERROR: i32 = 335544344;
/// 数据库文件损坏。
pub const ISC_DB_CORRUPT: i32 = 335544335;
/// 内存不足。
pub const ISC_VIRMEMEXH: i32 = 335544430;
/// 读出了 BLOB 的一部分,这一段还没有完。
pub const ISC_SEGMENT: i32 = 335544366;
/// BLOB 已读完。
pub const ISC_SEGSTR_EOF: i32 = 335544367;

// 服务参数。
pub const ISC_SPB_VERSION: u8 = 2;
pub const ISC_SPB_CURRENT_VERSION: u8 = 2;
pub const ISC_SPB_USER_NAME: u8 = 28;
pub const ISC_SPB_BKP_FILE: u8 = 5;
pub const ISC_SPB_DBNAME: u8 = 106;
pub const ISC_SPB_VERBOSE: u8 = 107;
pub const ISC_SPB_OPTIONS: u8 = 108;
pub const ISC_SPB_PRP_DB_ONLINE: u32 = 0x0200;

pub const ISC_SPB_BKP_IGNORE_CHECKSUMS: u32 = 0x0001;
pub const ISC_SPB_BKP_IGNORE_LIMBO: u32 = 0x0002;
pub const ISC_SPB_BKP_METADATA_ONLY: u32 = 0x0004;
pub const ISC_SPB_BKP_NO_GARBAGE_COLLECT: u32 = 0x0008;
pub const ISC_SPB_BKP_NO_TRIGGERS: u32 = 0x8000;
pub const ISC_SPB_RES_METADATA_ONLY: u32 = 0x0004;
pub const ISC_SPB_RES_DEACTIVATE_IDX: u32 = 0x0100;
pub const ISC_SPB_RES_NO_SHADOW: u32 = 0x0200;
/// 不恢复约束。禁止使用,见 [`restore`](super::svc::restore)。
pub const ISC_SPB_RES_NO_VALIDITY: u32 = 0x0400;
pub const ISC_SPB_RES_CREATE: u32 = 0x2000;

/// 级别 1 备份。
pub const BACKUP_PLAIN: u32 = ISC_SPB_BKP_NO_GARBAGE_COLLECT | ISC_SPB_BKP_NO_TRIGGERS;
/// 级别 2 备份。
pub const BACKUP_IGNORE_ERRORS: u32 = BACKUP_PLAIN | ISC_SPB_BKP_IGNORE_CHECKSUMS | ISC_SPB_BKP_IGNORE_LIMBO;
/// 仅结构备份。
pub const BACKUP_METADATA_ONLY: u32 = BACKUP_PLAIN | ISC_SPB_BKP_METADATA_ONLY;
/// 恢复。
pub const RESTORE_FULL: u32 = ISC_SPB_RES_CREATE | ISC_SPB_RES_NO_SHADOW;
/// 仅结构恢复。
pub const RESTORE_METADATA_ONLY: u32 = RESTORE_FULL | ISC_SPB_RES_DEACTIVATE_IDX | ISC_SPB_RES_METADATA_ONLY;

pub const ISC_ACTION_SVC_BACKUP: u8 = 1;
pub const ISC_ACTION_SVC_RESTORE: u8 = 2;
pub const ISC_ACTION_SVC_PROPERTIES: u8 = 8;

// 查询回复中的项目代码。
pub const ISC_INFO_END: u8 = 1;
pub const ISC_INFO_SVC_SERVER_VERSION: u8 = 55;
pub const ISC_INFO_SVC_LINE: u8 = 62;
/// 依次为 page、record、blob、data、index、pointer、tip。
pub const ISC_INFO_ERRORS: [u8; 7] = [54, 55, 56, 57, 58, 59, 60];
pub const ISC_INFO_DB_SQL_DIALECT: u8 = 62;

pub const ISC_INFO_BLOB_TOTAL_LENGTH: u8 = 6;
/// 0 是分段,1 是流。
pub const ISC_INFO_BLOB_TYPE: u8 = 7;

// 新建 BLOB 的参数。
pub const ISC_BPB_VERSION1: u8 = 1;
pub const ISC_BPB_TYPE: u8 = 3;

// 连接参数。
pub const ISC_DPB_VERSION1: u8 = 1;
pub const ISC_DPB_PAGE_SIZE: u8 = 4;
pub const ISC_DPB_VERIFY: u8 = 9;
pub const ISC_DPB_SWEEP: u8 = 10;
pub const ISC_DPB_NO_GARBAGE_COLLECT: u8 = 16;
pub const ISC_DPB_USER_NAME: u8 = 28;
pub const ISC_DPB_LC_CTYPE: u8 = 48;
pub const ISC_DPB_SQL_DIALECT: u8 = 63;
pub const ISC_DPB_NO_DB_TRIGGERS: u8 = 72;

// `isc_dpb_verify` 的标志位。
pub const ISC_DPB_PAGES: u8 = 1;
pub const ISC_DPB_RECORDS: u8 = 2;
pub const ISC_DPB_NO_UPDATE: u8 = 16;
pub const ISC_DPB_REPAIR: u8 = 32;
pub const ISC_DPB_IGNORE: u8 = 64;

/// 诊断:只检查,不修改。
pub const VERIFY_DIAGNOSE: u8 = ISC_DPB_PAGES | ISC_DPB_RECORDS | ISC_DPB_NO_UPDATE;
/// 收回没有归属的页,其他一概不动。进程中途结束时会留下这种页,数据没有问题,但校验会算作错误。
pub const VERIFY_RECLAIM: u8 = ISC_DPB_PAGES | ISC_DPB_RECORDS;
/// 修补:标记或去除损坏的部分。
pub const VERIFY_MEND: u8 = ISC_DPB_PAGES | ISC_DPB_RECORDS | ISC_DPB_REPAIR | ISC_DPB_IGNORE;

// 事务参数。
pub const ISC_TPB_VERSION3: u8 = 3;
pub const ISC_TPB_CONCURRENCY: u8 = 2;
pub const ISC_TPB_NOWAIT: u8 = 7;
pub const ISC_TPB_READ: u8 = 8;
pub const ISC_TPB_WRITE: u8 = 9;

pub const DSQL_CLOSE: u16 = 1;
pub const DSQL_DROP: u16 = 2;
/// `isc_dsql_fetch` 读完全部行时的返回值。
pub const FETCH_END: isize = 100;

// XSQLVAR 的类型。最低位为 1 表示可以为空。
pub const SQL_VARYING: i16 = 448;
pub const SQL_TEXT: i16 = 452;
pub const SQL_DOUBLE: i16 = 480;
pub const SQL_FLOAT: i16 = 482;
pub const SQL_LONG: i16 = 496;
pub const SQL_SHORT: i16 = 500;
pub const SQL_TIMESTAMP: i16 = 510;
pub const SQL_BLOB: i16 = 520;
pub const SQL_ARRAY: i16 = 540;
pub const SQL_QUAD: i16 = 550;
pub const SQL_TYPE_TIME: i16 = 560;
pub const SQL_TYPE_DATE: i16 = 570;
pub const SQL_INT64: i16 = 580;
