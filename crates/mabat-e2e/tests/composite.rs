//! Composite keys on every database: loading by tuples of keys, collections, links and
//! references by several columns, and saving and deleting them.

use mabat::{Conn, Key, Mabat, View, ViewEncoder};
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
    PRIMARY KEY (order_id, line_no)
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
INSERT INTO order_line VALUES (1, 1, 'bolt', 10), (1, 2, 'nut', 20), (2, 1, 'gear', 3);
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
    ($conn:expr, $keys:expr) => {{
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
        // An override that takes one array where the key has two columns is refused
        let wrong = tuned.replace($keys, "a.order_id IN (SELECT 1)");
        let report = Mabat::builder().register::<Stock>().overrides("Stock", &wrong).check($conn).await.unwrap();
        assert!(!report.is_ok(), "{report}");
    }};
}

const ROWS: &str = "(a.order_id, a.line_no) IN (:keys)";

#[tokio::test]
async fn sqlite() {
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:").await.unwrap();
    conn.execute(SCHEMA).await.unwrap();
    registry!(&mut conn, ROWS);
    scenario(&mut conn).await;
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
    registry!(&mut conn, "(a.order_id, a.line_no) IN (SELECT * FROM unnest($1::int8[], $2::int4[]))");
    scenario(&mut conn).await;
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
    registry!(&mut conn, ROWS);
    scenario(&mut conn).await;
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
