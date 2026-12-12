//! Composite keys on every database: loading by tuples of keys, collections, links and
//! references by several columns, streams, graphs, enums in a table per variant, concurrent
//! loads, overrides with shadow mode, schema snapshots, and saving and deleting.

use futures_util::TryStreamExt;
use mabat::{Conn, Key, Mabat, Pooled, Ref, View, ViewDecoder, ViewEncoder};
use sqlx::{AssertSqlSafe, Connection, Executor};

const SCHEMA: &str = r#"
CREATE TABLE orders (
    id       BIGINT PRIMARY KEY,
    customer VARCHAR(50) NOT NULL
);
CREATE TABLE order_line (
    order_id BIGINT NOT NULL REFERENCES orders (id),
    line_no  INT NOT NULL,
    product  VARCHAR(50) NOT NULL,
    quantity INT NOT NULL,
    packing  VARCHAR(10) NOT NULL DEFAULT 'none',
    PRIMARY KEY (order_id, line_no)
);
CREATE TABLE boxed (
    order_id BIGINT NOT NULL,
    line_no  INT NOT NULL,
    box_size INT NOT NULL,
    PRIMARY KEY (order_id, line_no),
    FOREIGN KEY (order_id, line_no) REFERENCES order_line (order_id, line_no)
);
CREATE TABLE allocation (
    order_id  BIGINT NOT NULL,
    line_no   INT NOT NULL,
    seq       INT NOT NULL,
    warehouse VARCHAR(50) NOT NULL,
    PRIMARY KEY (order_id, line_no, seq),
    FOREIGN KEY (order_id, line_no) REFERENCES order_line (order_id, line_no)
);
CREATE TABLE tag (
    id   BIGINT PRIMARY KEY,
    name VARCHAR(50) NOT NULL
);
CREATE TABLE line_tag (
    order_id BIGINT NOT NULL,
    line_no  INT NOT NULL,
    tag_id   BIGINT NOT NULL REFERENCES tag (id),
    PRIMARY KEY (order_id, line_no, tag_id),
    FOREIGN KEY (order_id, line_no) REFERENCES order_line (order_id, line_no)
);
CREATE TABLE shipment (
    id       BIGINT PRIMARY KEY,
    carrier  VARCHAR(50) NOT NULL,
    order_id BIGINT,
    line_no  INT,
    FOREIGN KEY (order_id, line_no) REFERENCES order_line (order_id, line_no)
);
INSERT INTO orders VALUES (1, 'Ada'), (2, 'Grace');
INSERT INTO order_line VALUES (1, 1, 'bolt', 10, 'none'), (1, 2, 'nut', 20, 'none'), (2, 1, 'gear', 3, 'boxed');
INSERT INTO boxed VALUES (2, 1, 40);
INSERT INTO allocation VALUES (1, 1, 1, 'north'), (1, 1, 2, 'south'), (2, 1, 1, 'east');
INSERT INTO tag VALUES (1, 'fragile'), (2, 'heavy');
INSERT INTO line_tag VALUES (1, 1, 1), (1, 1, 2), (2, 1, 2);
INSERT INTO shipment VALUES (1, 'post', 1, 2), (2, 'rail', 2, 1), (3, 'none', NULL, NULL);
"#;

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct Line {
    order_id: i64,
    line_no: i32,
    product: String,
    quantity: i32,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Allocation>,
    #[view(child(through = "line_tag", fk = "order_id, line_no", target = "tag_id", order_by = "id"))]
    tags: Vec<Tag>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "allocation", key = "order_id, line_no, seq")]
struct Allocation {
    order_id: i64,
    line_no: i32,
    seq: i32,
    warehouse: String,
}

/// No field holds the columns of its key.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "allocation", key = "order_id, line_no, seq")]
struct Warehouse {
    warehouse: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct Stock {
    product: String,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    warehouses: Vec<Warehouse>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "tag")]
struct Tag {
    id: i64,
    name: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "orders")]
struct Order {
    id: i64,
    customer: String,
    #[view(child(fk = "order_id", order_by = "line_no"))]
    lines: Vec<Line>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct LineKey {
    order_id: i64,
    line_no: i32,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "shipment")]
struct Shipment {
    id: i64,
    carrier: String,
    #[view(to_one(fk = "order_id, line_no"))]
    line: Option<LineKey>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "shipment")]
struct ShipmentJoined {
    id: i64,
    #[view(to_one(fk = "order_id, line_no", join))]
    line: Option<Stock>,
}

/// A view whose key is not the primary key of its table: a snapshot check warns.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id")]
struct LineByOrder {
    product: String,
}

/// How a line is packed: in a table per variant, whose key is the composite key of the line.
#[derive(View, Debug, PartialEq, Clone)]
#[view(tag = "packing", strategy = "table_per_variant")]
enum Packing {
    #[view(tag_value = "none")]
    Loose,
    #[view(table = "boxed", key = "order_id, line_no", tag_value = "boxed")]
    Boxed { box_size: i32 },
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct PackedLine {
    order_id: i64,
    line_no: i32,
    product: String,
    #[view(embed)]
    packing: Packing,
}

/// Lines and their allocations as a graph: entities are identified by their composite keys.
#[derive(View, Debug)]
#[view(table = "order_line", key = "order_id, line_no")]
struct LineNode {
    order_id: i64,
    line_no: i32,
    product: String,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Ref<AllocationNode>>,
}

#[derive(View, Debug)]
#[view(table = "allocation", key = "order_id, line_no, seq")]
struct AllocationNode {
    seq: i32,
    warehouse: String,
    #[view(to_one(fk = "order_id, line_no"))]
    line: Ref<LineNode>,
}

/// Streams and graphs, before anything is saved.
async fn streams_and_graphs<C: Conn>(conn: &mut C)
where
    Line: ViewDecoder<C::Backend>,
    LineNode: ViewDecoder<C::Backend>,
{
    // A stream reads the keys, then loads them a batch at a time, in order
    let all = mabat::load_generated::<Line>().order_by("product").all(conn).await.unwrap();
    assert_eq!(all.iter().map(|l| l.product.as_str()).collect::<Vec<_>>(), ["bolt", "gear", "nut"]);
    for batch_size in [1, 2, 10] {
        let load = mabat::load_generated::<Line>().order_by("product").batch_size(batch_size);
        let streamed: Vec<Line> = load.stream(conn).try_collect().await.unwrap();
        assert!(streamed == all, "batch size {batch_size}");
    }
    let load = mabat::load_generated::<Line>().filter_by(|l| l.quantity.ge(10)).order_by_desc("quantity");
    let streamed: Vec<Line> = load.batch_size(1).stream(conn).try_collect().await.unwrap();
    assert_eq!(streamed.iter().map(|l| (l.order_id, l.line_no)).collect::<Vec<_>>(), [(1, 2), (1, 1)]);

    // A graph: the allocations of a line reference the entity of the line, fetched once
    let graph = mabat::load_generated::<LineNode>().by_key((1, 1)).graph(conn).await.unwrap();
    let root = graph.root().unwrap();
    assert_eq!((root.order_id, root.line_no, root.product.as_str()), (1, 1, "bolt"));
    let allocations: Vec<&AllocationNode> = root.allocations(&graph).collect();
    let found: Vec<(i32, &str)> = allocations.iter().map(|a| (a.seq, a.warehouse.as_str())).collect();
    assert_eq!(found, [(1, "north"), (2, "south")]);
    assert!(allocations.iter().all(|a| std::ptr::eq(a.line(&graph), root)));
    assert_eq!((graph.count::<LineNode>(), graph.count::<AllocationNode>()), (1, 2));
    let graph = mabat::load_generated::<LineNode>().order_by("product").graph(conn).await.unwrap();
    assert_eq!((graph.count::<LineNode>(), graph.count::<AllocationNode>()), (3, 3));
    // As JSON, an entity is named by its view and the values of its key
    let json = mabat::load_generated::<LineNode>().by_key((2, 1)).graph_json(conn).await.unwrap();
    assert_eq!(json[0]["$id"], "LineNode:2/1");
    assert_eq!(json[0]["allocations"][0]["line"], serde_json::json!({ "$ref": "LineNode:2/1" }));
}

/// An enum in a table per variant, under a composite key: loaded, changed and removed.
async fn variants<C: Conn>(conn: &mut C)
where
    C::Backend: Send,
    <C::Backend as sqlx::Database>::Connection: Send,
    PackedLine: ViewEncoder<C::Backend>,
{
    let load = |order_id: i64, line_no: i32| mabat::load_generated::<PackedLine>().by_key((order_id, line_no));
    let gear = load(2, 1).one(conn).await.unwrap();
    assert_eq!(gear.packing, Packing::Boxed { box_size: 40 });
    let lines = mabat::load_generated::<PackedLine>().by_keys([(1, 2), (2, 1)]).order_by("product").all(conn).await;
    let packings: Vec<Packing> = lines.unwrap().into_iter().map(|l| l.packing).collect();
    assert_eq!(packings, [Packing::Boxed { box_size: 40 }, Packing::Loose]);

    // The row of a variant is written with the key of its line, and deleted with its variant
    let mut nut = load(1, 2).one(conn).await.unwrap();
    assert_eq!(nut.packing, Packing::Loose);
    nut.packing = Packing::Boxed { box_size: 12 };
    mabat::save(&mut nut, conn).await.unwrap();
    assert_eq!(load(1, 2).one(conn).await.unwrap().packing, Packing::Boxed { box_size: 12 });
    let mut after = nut.clone();
    after.packing = Packing::Boxed { box_size: 24 };
    mabat::save_changes(&nut, &mut after, conn).await.unwrap();
    assert_eq!(load(1, 2).one(conn).await.unwrap().packing, Packing::Boxed { box_size: 24 });
    let mut gear = gear;
    gear.packing = Packing::Loose;
    mabat::save(&mut gear, conn).await.unwrap();
    assert_eq!(load(2, 1).one(conn).await.unwrap().packing, Packing::Loose);
    assert_eq!(load(1, 2).one(conn).await.unwrap().packing, Packing::Boxed { box_size: 24 });
}

fn allocation(order_id: i64, line_no: i32, seq: i32, warehouse: &str) -> Allocation {
    Allocation { order_id, line_no, seq, warehouse: warehouse.into() }
}

fn names(tags: &[Tag]) -> Vec<&str> {
    tags.iter().map(|tag| tag.name.as_str()).collect()
}

async fn scenario<C: Conn>(conn: &mut C)
where
    C::Backend: Send,
    <C::Backend as sqlx::Database>::Connection: Send,
    Line: ViewEncoder<C::Backend>,
    Allocation: ViewEncoder<C::Backend>,
    Stock: ViewEncoder<C::Backend>,
    Warehouse: ViewEncoder<C::Backend>,
    Tag: ViewEncoder<C::Backend>,
    Order: ViewEncoder<C::Backend>,
    LineKey: ViewEncoder<C::Backend>,
    Shipment: ViewEncoder<C::Backend>,
    ShipmentJoined: ViewEncoder<C::Backend>,
{
    let line = |order_id: i64, line_no: i32| mabat::load_generated::<Line>().by_key((order_id, line_no));

    // By key, a tuple of the types of the key fields
    let bolt = line(1, 1).one(conn).await.unwrap();
    assert_eq!((bolt.product.as_str(), bolt.quantity), ("bolt", 10));
    assert_eq!(bolt.allocations, [allocation(1, 1, 1, "north"), allocation(1, 1, 2, "south")]);
    assert_eq!(names(&bolt.tags), ["fragile", "heavy"]);
    // (1, 2) and (2, 1), not every combination of their parts
    let lines = mabat::load_generated::<Line>().by_keys([(1, 2), (2, 1)]).order_by("product").all(conn).await.unwrap();
    assert_eq!(lines.iter().map(|l| l.product.as_str()).collect::<Vec<_>>(), ["gear", "nut"]);
    assert_eq!(names(&lines[0].tags), ["heavy"]);
    assert!(lines[1].allocations.is_empty());
    assert_eq!(mabat::load_generated::<Line>().by_keys([(1, 1), (2, 2)]).count(conn).await.unwrap(), 1);
    let untyped = mabat::load_generated::<Line>().by_key_value(Key::from((2_i64, 1_i64)));
    assert_eq!(untyped.one(conn).await.unwrap().product, "gear");

    // Keys that no field holds, filters, orders and pages
    let stock = mabat::load_generated::<Stock>().order_by_desc("quantity").limit(2).all(conn).await.unwrap();
    assert_eq!(
        stock.iter().map(|s| (s.product.as_str(), s.warehouses.len())).collect::<Vec<_>>(),
        [("nut", 0), ("bolt", 2)]
    );
    let load = mabat::load_generated::<Line>().filter_by(|l| l.quantity.ge(10)).order_by("line_no");
    assert_eq!(load.all(conn).await.unwrap().iter().map(|l| l.line_no).collect::<Vec<_>>(), [1, 2]);

    // Below a view with a key of one column, with nested arguments
    let orders = mabat::load_generated::<Order>().order_by("id").all(conn).await.unwrap();
    assert_eq!(orders[0].lines.len(), 2);
    assert_eq!(orders[0].lines[0].allocations.len(), 2);
    assert_eq!(names(&orders[1].lines[0].tags), ["heavy"]);
    let first = mabat::Nested::new().limit(1);
    let orders = mabat::load_generated::<Order>().order_by("id").nested("lines", first).all(conn).await.unwrap();
    assert_eq!(orders.iter().map(|o| o.lines.len()).collect::<Vec<_>>(), [1, 1]);
    let south = mabat::Nested::new().filter(mabat::filter::col("warehouse").eq("south"));
    assert_eq!(line(1, 1).nested("allocations", south).one(conn).await.unwrap().allocations.len(), 1);

    // References by two columns: by a query, and joined
    let shipments = mabat::load_generated::<Shipment>().order_by("id").all(conn).await.unwrap();
    let keys: Vec<Option<(i64, i32)>> =
        shipments.iter().map(|s| s.line.as_ref().map(|l| (l.order_id, l.line_no))).collect();
    assert_eq!(keys, [Some((1, 2)), Some((2, 1)), None]);
    let joined = mabat::load_generated::<ShipmentJoined>().order_by("id").all(conn).await.unwrap();
    let stock = joined[1].line.as_ref().unwrap();
    assert_eq!((stock.product.as_str(), stock.warehouses.len()), ("gear", 1));
    assert_eq!(joined[2].line, None);

    // A whole save: the row is updated, its allocations made equal to the value's, its tags replaced
    let mut bolt = bolt;
    bolt.quantity = 11;
    bolt.allocations.remove(0);
    bolt.allocations.push(allocation(1, 1, 3, "west"));
    bolt.tags.retain(|tag| tag.name == "heavy");
    mabat::save(&mut bolt, conn).await.unwrap();
    let saved = line(1, 1).one(conn).await.unwrap();
    assert_eq!(saved, bolt);
    let gear = line(2, 1).one(conn).await.unwrap();
    assert_eq!((gear.quantity, gear.allocations.len(), gear.tags.len()), (3, 1, 1));

    // Only what changed
    let mut after = saved.clone();
    after.product = "bolt M8".into();
    after.allocations[0].warehouse = "depot".into();
    after.allocations.pop();
    mabat::save_changes(&saved, &mut after, conn).await.unwrap();
    let saved = line(1, 1).one(conn).await.unwrap();
    assert_eq!((saved.product.as_str(), saved.quantity), ("bolt M8", 11));
    assert_eq!(saved.allocations, [allocation(1, 1, 2, "depot")]);

    // A new line with what it owns, and many values at once
    let mut cog = Line {
        order_id: 2,
        line_no: 2,
        product: "cog".into(),
        quantity: 7,
        allocations: vec![allocation(2, 2, 1, "north")],
        tags: vec![Tag { id: 1, name: "fragile".into() }],
    };
    mabat::save(&mut cog, conn).await.unwrap();
    assert_eq!(line(2, 2).one(conn).await.unwrap(), cog);
    let load = mabat::load_generated::<Line>().by_keys([(1, 2), (2, 2)]).order_by("product");
    let mut lines = load.all(conn).await.unwrap();
    lines[0].quantity = 70;
    lines[1].allocations.push(allocation(1, 2, 1, "south"));
    mabat::save_all(&mut lines, conn).await.unwrap();
    assert_eq!(line(2, 2).one(conn).await.unwrap().quantity, 70);
    assert_eq!(line(1, 2).one(conn).await.unwrap().allocations, [allocation(1, 2, 1, "south")]);

    // A reference by two columns writes both, or NULLs
    let mut shipment = mabat::load_generated::<Shipment>().by_key(3).one(conn).await.unwrap();
    shipment.line = Some(LineKey { order_id: 2, line_no: 2 });
    mabat::save(&mut shipment, conn).await.unwrap();
    let saved = mabat::load_generated::<Shipment>().by_key(3).one(conn).await.unwrap();
    assert_eq!(saved.line, Some(LineKey { order_id: 2, line_no: 2 }));
    let mut after = saved.clone();
    after.line = None;
    mabat::save_changes(&saved, &mut after, conn).await.unwrap();
    assert_eq!(mabat::load_generated::<Shipment>().by_key(3).one(conn).await.unwrap().line, None);

    // Deleting a line deletes what it owns
    assert!(mabat::delete::<Line, _>((2, 2), conn).await.unwrap());
    assert!(!mabat::delete::<Line, _>((2, 2), conn).await.unwrap());
    assert_eq!(line(2, 2).optional(conn).await.unwrap(), None);
    assert_eq!(mabat::load_generated::<Allocation>().by_key((2, 2, 1)).optional(conn).await.unwrap(), None);
}

/// The checks of a registry pass on the generated queries, and an override of a collection
/// takes the keys of its parents as rows.
macro_rules! registry {
    ($db:ty, $conn:expr, $keys:expr) => {{
        let builder = Mabat::builder().register::<Order>().register::<Shipment>().register::<ShipmentJoined>();
        let mabat = builder.build($conn).await.unwrap();
        assert!(mabat.report().is_ok(), "{}", mabat.report());
        assert_eq!(mabat.load::<Order>().by_key(2).one($conn).await.unwrap().lines[0].product, "gear");

        let tuned = format!(
            "[query.warehouses]\nsql = '''SELECT a.order_id AS \"$key.0\", a.line_no AS \"$key.1\", a.seq AS \"$key.2\", \
             a.order_id AS \"$parent.0\", a.line_no AS \"$parent.1\", upper(a.warehouse) AS \"warehouse\" \
             FROM allocation a WHERE {} ORDER BY a.seq'''\n",
            $keys
        );
        let builder = Mabat::builder().register::<Stock>().overrides("Stock", &tuned);
        let mabat = builder.build($conn).await.unwrap();
        assert!(mabat.report().is_ok(), "{}", mabat.report());
        let stock = mabat.load::<Stock>().by_keys([Key::from((1_i64, 1_i64)), Key::from((2_i64, 1_i64))]);
        let stock = stock.order_by("product").all($conn).await.unwrap();
        let warehouses: Vec<Vec<&str>> =
            stock.iter().map(|s| s.warehouses.iter().map(|w| w.warehouse.as_str()).collect()).collect();
        assert_eq!(warehouses, [vec!["NORTH", "SOUTH"], vec!["EAST"]]);
        // Shadow mode compares the rows of an override with those of the generated query, by the
        // composite keys of the rows and of their parents
        let shadowed = |sql: &str| sql.replace("'''\n", "'''\nshadow = true\n");
        let same = shadowed(&tuned.replace("upper(a.warehouse)", "a.warehouse"));
        let mabat = Mabat::builder().register::<Stock>().overrides("Stock", &same).build($conn).await.unwrap();
        assert_eq!(mabat.load::<Stock>().all($conn).await.unwrap().len(), 3);
        let stats = mabat.shadow_stats();
        assert_eq!((stats[0].query.as_str(), stats[0].runs, stats[0].mismatches), ("warehouses", 1, 0));
        let different = shadowed(&tuned);
        let mabat = Mabat::builder().register::<Stock>().overrides("Stock", &different).build($conn).await.unwrap();
        mabat.load::<Stock>().all($conn).await.unwrap();
        assert_eq!(mabat.shadow_stats()[0].mismatches, 1);

        // Against a snapshot of the schema: the composite keys are the primary keys of their
        // tables and their links hold the same kinds of key; a key of some of the columns of
        // a primary key is reported
        let snapshot = mabat::schema::snapshot($conn).await.unwrap();
        let line = snapshot.table("order_line").unwrap();
        assert_eq!(line.primary_key, ["order_id", "line_no"]);
        let builder = Mabat::<$db>::builder().register::<Order>().register::<Shipment>().register::<ShipmentJoined>();
        let manifest = builder.register::<Stock>().register::<PackedLine>().register::<LineById>().manifest().unwrap();
        let report = manifest.check_snapshot(&snapshot, "schema.json", &[]).unwrap();
        assert!(report.diagnostics().is_empty(), "{report}");
        let manifest = Mabat::<$db>::builder().register::<LineByOrder>().manifest().unwrap();
        let report = manifest.check_snapshot(&snapshot, "schema.json", &[]).unwrap();
        let found: Vec<(&str, &str)> = report.diagnostics().iter().map(|d| (d.code, d.summary.as_str())).collect();
        let expected = "LineByOrder.$root: the key of LineByOrder, `order_line.order_id`, is not the primary key of \
                        `order_line`";
        assert_eq!(found, [("M0206", expected)]);
        // A link by columns of another kind than the key's is found, column by column
        let mut changed = snapshot.clone();
        let allocation = changed.tables.iter_mut().find(|t| t.name == "allocation").unwrap();
        let column = allocation.columns.iter_mut().find(|c| c.name == "line_no").unwrap();
        column.r#type = "TEXT".into();
        column.declared = "text".into();
        let manifest = Mabat::<$db>::builder().register::<Stock>().manifest().unwrap();
        let report = manifest.check_snapshot(&changed, "schema.json", &[]).unwrap();
        assert!(report.errors().any(|d| d.code == "M0205" && d.summary.contains("allocation.line_no")), "{report}");

        // An override that takes one array where the key has two columns is refused
        let wrong = tuned.replace($keys, "a.order_id IN (SELECT 1)");
        let report = Mabat::builder().register::<Stock>().overrides("Stock", &wrong).check($conn).await.unwrap();
        assert!(!report.is_ok(), "{report}");
    }};
}

/// The queries of a level run at the same time on connections of a pool, and load the same.
macro_rules! pooled {
    ($conn:expr, $($pooled:expr),+) => {{
        let orders = mabat::load_generated::<Order>().order_by("id").all($conn).await.unwrap();
        let shipments = mabat::load_generated::<ShipmentJoined>().order_by("id").all($conn).await.unwrap();
        $(
            let mut pooled = $pooled;
            assert_eq!(mabat::load_generated::<Order>().order_by("id").all(&mut pooled).await.unwrap(), orders);
            let load = mabat::load_generated::<ShipmentJoined>().order_by("id");
            assert_eq!(load.all(&mut pooled).await.unwrap(), shipments);
            let load = mabat::load_generated::<Line>().by_keys([(1, 1), (2, 1)]);
            assert_eq!(load.count(&mut pooled).await.unwrap(), 2);
        )+
    }};
}

const ROWS: &str = "(a.order_id, a.line_no) IN (:keys)";

#[tokio::test]
async fn sqlite() {
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:").await.unwrap();
    conn.execute(SCHEMA).await.unwrap();
    registry!(sqlx::Sqlite, &mut conn, ROWS);
    streams_and_graphs(&mut conn).await;
    scenario(&mut conn).await;
    variants(&mut conn).await;

    // A pool needs a file: in-memory databases are one per connection
    let file = mabat_e2e::TempFile(std::env::temp_dir().join(format!("mabat-composite-{}.db", std::process::id())));
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&file.0).create_if_missing(true);
    let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(3).connect_with(options).await.unwrap();
    pool.execute(SCHEMA).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    pooled!(&mut *conn, Pooled::read_committed(&pool, 3));
    drop(conn);
    pool.close().await;
}

#[tokio::test]
async fn postgres() {
    let Ok(url) = std::env::var("MABAT_TEST_DATABASE_URL") else {
        eprintln!("skipping: MABAT_TEST_DATABASE_URL is not set (see scripts/with-postgres.sh)");
        return;
    };
    let mut conn = sqlx::PgConnection::connect(&url).await.unwrap();
    let schema = format!("mabat_composite_{}", std::process::id());
    let setup = format!(
        "DROP SCHEMA IF EXISTS \"{schema}\" CASCADE; CREATE SCHEMA \"{schema}\"; SET search_path TO \"{schema}\""
    );
    conn.execute(AssertSqlSafe(setup)).await.unwrap();
    conn.execute(SCHEMA).await.unwrap();
    // An array for each column of the key, unnested into rows
    registry!(sqlx::Postgres, &mut conn, "(a.order_id, a.line_no) IN (SELECT * FROM unnest($1::int8[], $2::int4[]))");
    streams_and_graphs(&mut conn).await;
    // In one shared snapshot, or each query seeing what is committed
    let search_path = format!("SET search_path TO \"{schema}\"");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move { conn.execute(AssertSqlSafe(search_path)).await.map(drop) })
        })
        .connect(&url)
        .await
        .unwrap();
    pooled!(&mut conn, Pooled::snapshot(&pool, 3), Pooled::read_committed(&pool, 3));
    pool.close().await;
    scenario(&mut conn).await;
    variants(&mut conn).await;
    conn.execute(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE"))).await.unwrap();
}

#[tokio::test]
async fn mysql() {
    let Ok(url) = std::env::var("MABAT_TEST_MYSQL_URL") else {
        eprintln!("skipping: MABAT_TEST_MYSQL_URL is not set (see scripts/with-mysql.sh)");
        return;
    };
    let mut conn = sqlx::MySqlConnection::connect(&url).await.unwrap();
    let database = format!("mabat_composite_{}", std::process::id());
    let setup = format!("DROP DATABASE IF EXISTS `{database}`; CREATE DATABASE `{database}`; USE `{database}`");
    conn.execute(AssertSqlSafe(setup)).await.unwrap();
    conn.execute(SCHEMA).await.unwrap();
    registry!(sqlx::MySql, &mut conn, ROWS);
    streams_and_graphs(&mut conn).await;
    let options: sqlx::mysql::MySqlConnectOptions = url.parse().unwrap();
    let pool = sqlx::mysql::MySqlPoolOptions::new().max_connections(3).connect_with(options.database(&database));
    let pool = pool.await.unwrap();
    pooled!(&mut conn, Pooled::read_committed(&pool, 3));
    pool.close().await;
    scenario(&mut conn).await;
    variants(&mut conn).await;
    conn.execute(AssertSqlSafe(format!("DROP DATABASE `{database}`"))).await.unwrap();
}

/// A GraphQL field by key takes an argument for each column of the key.
#[tokio::test]
async fn graphql_fields_take_the_columns_of_the_key() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
    pool.execute(SCHEMA).await.unwrap();
    let schema = mabat_graphql::schema(&pool).by_key::<Line>("line").by_key::<Stock>("stock").finish().unwrap();
    let query = "{ line(order_id: 1, line_no: 1) { product allocations { warehouse } tags { name } } }";
    let response = schema.execute(query).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    let expected = serde_json::json!({ "line": {
        "product": "bolt",
        "allocations": [{ "warehouse": "north" }, { "warehouse": "south" }],
        "tags": [{ "name": "fragile" }, { "name": "heavy" }],
    } });
    assert_eq!(response.data.into_json().unwrap(), expected);
    // Without fields for the key, the arguments are named after its columns
    let response = schema.execute("{ stock(order_id: 2, line_no: 1) { product } }").await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    assert_eq!(response.data.into_json().unwrap(), serde_json::json!({ "stock": { "product": "gear" } }));
    let response = schema.execute("{ line(order_id: 9, line_no: 9) { product } }").await;
    assert_eq!(response.data.into_json().unwrap(), serde_json::json!({ "line": null }));
}

/// The key of a line as a type of its own: a struct embedded in the views it identifies.
#[derive(View, Debug, PartialEq, Clone)]
#[view(embedded)]
struct LineId {
    order_id: i64,
    line_no: i32,
}

impl From<LineId> for Key {
    fn from(id: LineId) -> Key {
        (id.order_id, id.line_no).into()
    }
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct LineById {
    #[view(embed, key)]
    id: LineId,
    product: String,
    quantity: i32,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Allocation>,
}

#[tokio::test]
async fn a_key_can_be_an_embedded_struct() {
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:").await.unwrap();
    conn.execute(SCHEMA).await.unwrap();

    // The columns of the key are selected once, as the fields of the struct
    let plan = mabat::plan::<LineById>().unwrap();
    assert_eq!(plan.key_alias, "id.order_id, id.line_no");
    let mabat = Mabat::builder().register::<LineById>().build(&mut conn).await.unwrap();
    assert!(mabat.report().is_ok(), "{}", mabat.report());

    let id = LineId { order_id: 1, line_no: 1 };
    let mut line = mabat.load::<LineById>().by_key(id.clone()).one(&mut conn).await.unwrap();
    assert_eq!((&line.id, line.product.as_str(), line.allocations.len()), (&id, "bolt", 2));
    let ids = [LineId { order_id: 2, line_no: 1 }, LineId { order_id: 1, line_no: 2 }];
    let lines = mabat.load::<LineById>().by_keys(ids).order_by("product").all(&mut conn).await.unwrap();
    assert_eq!(lines.iter().map(|l| l.product.as_str()).collect::<Vec<_>>(), ["gear", "nut"]);

    // Saved by its key, whole and changed, and inserted with it
    line.quantity = 12;
    line.allocations.pop();
    mabat::save(&mut line, &mut conn).await.unwrap();
    let saved = mabat.load::<LineById>().by_key(id.clone()).one(&mut conn).await.unwrap();
    assert_eq!(saved, line);
    assert_eq!(saved.allocations, [allocation(1, 1, 1, "north")]);
    let mut after = saved.clone();
    after.product = "bolt M8".into();
    mabat::save_changes(&saved, &mut after, &mut conn).await.unwrap();
    let saved = mabat.load::<LineById>().by_key(id.clone()).one(&mut conn).await.unwrap();
    assert_eq!((saved.product.as_str(), saved.quantity), ("bolt M8", 12));
    let new_id = LineId { order_id: 2, line_no: 5 };
    let mut new = LineById { id: new_id, product: "pin".into(), quantity: 1, allocations: vec![] };
    mabat::save(&mut new, &mut conn).await.unwrap();
    assert_eq!(mabat.load::<LineById>().by_key(new.id.clone()).one(&mut conn).await.unwrap(), new);
    assert!(mabat::delete::<LineById, _>(new.id.clone(), &mut conn).await.unwrap());
}
