//! Firebird 2.5.8 的常量,取自 `consts_pub.h`、`iberror.h` 和 `sqlda_pub.h`。

pub const ISC_ARG_END: isize = 0;
pub const ISC_ARG_GDS: isize = 1;
pub const ISC_ARG_CSTRING: isize = 3;

pub const ISC_BUG_CHECK: i32 = 335544333;

// 服务参数。
pub const ISC_SPB_VERSION: u8 = 2;
pub const ISC_SPB_CURRENT_VERSION: u8 = 2;
pub const ISC_SPB_USER_NAME: u8 = 28;
pub const ISC_SPB_BKP_FILE: u8 = 5;
pub const ISC_SPB_DBNAME: u8 = 106;
pub const ISC_SPB_VERBOSE: u8 = 107;
pub const ISC_SPB_OPTIONS: u8 = 108;
pub const ISC_SPB_PRP_DB_ONLINE: u32 = 0x0200;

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

// 连接参数。
pub const ISC_DPB_VERSION1: u8 = 1;
pub const ISC_DPB_PAGE_SIZE: u8 = 4;
pub const ISC_DPB_VERIFY: u8 = 9;
pub const ISC_DPB_NO_GARBAGE_COLLECT: u8 = 16;
pub const ISC_DPB_USER_NAME: u8 = 28;
pub const ISC_DPB_LC_CTYPE: u8 = 48;
pub const ISC_DPB_SQL_DIALECT: u8 = 63;
pub const ISC_DPB_NO_DB_TRIGGERS: u8 = 72;

// 事务参数。
pub const ISC_TPB_VERSION3: u8 = 3;
pub const ISC_TPB_CONCURRENCY: u8 = 2;
pub const ISC_TPB_NOWAIT: u8 = 7;
pub const ISC_TPB_WRITE: u8 = 9;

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
