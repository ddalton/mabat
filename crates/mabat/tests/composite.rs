//! Composite keys: views of tables whose key has several columns, the collections and
//! references that link to them by as many columns, and saving them.

mod common;

use common::TestDb;
use mabat::query::QueryPlan;
use mabat::{Key, Mabat, View};
use serde_json::json;

const DDL: &str = r#"
CREATE TABLE orders (
    id       BIGINT PRIMARY KEY,
    customer TEXT NOT NULL
);
CREATE TABLE order_line (
    order_id BIGINT NOT NULL REFERENCES orders (id),
    line_no  INT NOT NULL,
    product  TEXT NOT NULL,
    quantity INT NOT NULL,
    PRIMARY KEY (order_id, line_no)
);
CREATE TABLE allocation (
    order_id  BIGINT NOT NULL,
    line_no   INT NOT NULL,
    seq       INT NOT NULL,
    warehouse TEXT NOT NULL,
    PRIMARY KEY (order_id, line_no, seq),
    FOREIGN KEY (order_id, line_no) REFERENCES order_line (order_id, line_no)
);
CREATE TABLE tag (
    id   BIGINT PRIMARY KEY,
    name TEXT NOT NULL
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
    carrier  TEXT NOT NULL,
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

async fn setup(name: &str) -> Option<TestDb> {
    TestDb::new(name, DDL).await
}

/// A line of an order: its key is the order and the number of the line.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct OrderLine {
    order_id: i64,
    line_no: i32,
    product: String,
    quantity: i32,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<Allocation>,
    #[view(child(through = "line_tag", fk = "order_id, line_no", target = "tag_id", order_by = "name"))]
    tags: Vec<Tag>,
}

/// No field holds the columns of its key: they are selected as `$key.0`, `$key.1`, `$key.2`.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "allocation", key = "order_id, line_no, seq")]
struct Allocation {
    warehouse: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "tag")]
struct Tag {
    name: String,
}

/// A view with a key of one column, whose collection has a composite key.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "orders")]
struct Order {
    id: i64,
    customer: String,
    #[view(child(fk = "order_id", order_by = "line_no"))]
    lines: Vec<OrderLine>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct LineName {
    product: String,
}

/// References by a foreign key of two columns: by a query, and joined.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "shipment")]
struct Shipment {
    id: i64,
    carrier: String,
    #[view(to_one(fk = "order_id, line_no"))]
    line: Option<LineName>,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "shipment")]
struct ShipmentJoined {
    id: i64,
    #[view(to_one(fk = "order_id, line_no", join))]
    line: Option<OrderLine>,
}

fn names(tags: &[Tag]) -> Vec<&str> {
    tags.iter().map(|tag| tag.name.as_str()).collect()
}

#[tokio::test]
async fn loads_views_with_composite_keys() {
    let Some(mut db) = setup("composite_load").await else { return };

    let plan: QueryPlan = mabat::plan::<OrderLine>().unwrap();
    assert_eq!(plan.key_alias, "order_id, line_no");
    let by_keys = mabat::query::RootOptions { by_keys: true, ..Default::default() };
    let sql = mabat::query::select(&plan, &by_keys);
    assert!(
        sql.ends_with(
            "WHERE t0.\"order_id\" = ANY($1) AND t0.\"line_no\" = ANY($2) AND (t0.\"order_id\", t0.\"line_no\") IN \
             (SELECT * FROM unnest($1, $2))"
        ),
        "{sql}"
    );

    // By key, a tuple of the types of the key fields
    let line = mabat::load_generated::<OrderLine>().by_key((1, 1)).one(&mut db.conn).await.unwrap();
    assert_eq!((line.product.as_str(), line.quantity), ("bolt", 10));
    assert_eq!(line.allocations, [Allocation { warehouse: "north".into() }, Allocation { warehouse: "south".into() }]);
    assert_eq!(names(&line.tags), ["fragile", "heavy"]);
    // (1, 2) and (2, 1), not every combination of their parts: (1, 1) and (2, 2) are not asked for
    let load = mabat::load_generated::<OrderLine>().by_keys([(1, 2), (2, 1)]).order_by("product");
    let lines = load.all(&mut db.conn).await.unwrap();
    assert_eq!(lines.iter().map(|l| l.product.as_str()).collect::<Vec<_>>(), ["gear", "nut"]);
    assert_eq!(names(&lines[0].tags), ["heavy"]);
    assert!(lines[1].allocations.is_empty());
    let count = mabat::load_generated::<OrderLine>().by_keys([(1, 1), (2, 2)]).count(&mut db.conn).await.unwrap();
    assert_eq!(count, 1);
    let untyped = Key::from((2_i64, 1_i64));
    let line = mabat::load_generated::<OrderLine>().by_key_value(untyped).one(&mut db.conn).await.unwrap();
    assert_eq!(line.product, "gear");

    // All of them, filtered, ordered and paged
    let load = mabat::load_generated::<OrderLine>().filter_by(|l| l.quantity.ge(10)).order_by_desc("quantity");
    let lines = load.limit(5).all(&mut db.conn).await.unwrap();
    assert_eq!(lines.iter().map(|l| (l.order_id, l.line_no)).collect::<Vec<_>>(), [(1, 2), (1, 1)]);
    assert_eq!(lines[1].allocations.len(), 2);

    // Below a view with a key of one column
    let orders = mabat::load_generated::<Order>().order_by("id").all(&mut db.conn).await.unwrap();
    assert_eq!(orders[0].lines.len(), 2);
    assert_eq!(orders[0].lines[0].allocations.len(), 2);
    assert_eq!(names(&orders[1].lines[0].tags), ["heavy"]);

    // References by two columns
    let shipments = mabat::load_generated::<Shipment>().order_by("id").all(&mut db.conn).await.unwrap();
    let products: Vec<Option<&str>> = shipments.iter().map(|s| s.line.as_ref().map(|l| l.product.as_str())).collect();
    assert_eq!(products, [Some("nut"), Some("gear"), None]);
    let plan = mabat::plan::<ShipmentJoined>().unwrap();
    let sql = mabat::query::select(&plan, &Default::default());
    assert!(
        sql.contains(
            "LEFT JOIN \"order_line\" AS t1 ON t1.\"order_id\" = t0.\"order_id\" AND t1.\"line_no\" = t0.\"line_no\""
        ),
        "{sql}"
    );
    let joined = mabat::load_generated::<ShipmentJoined>().order_by("id").all(&mut db.conn).await.unwrap();
    assert_eq!(joined[1].line.as_ref().map(|l| (l.product.as_str(), names(&l.tags))), Some(("gear", vec!["heavy"])));
    assert_eq!(joined[1].line.as_ref().unwrap().allocations.len(), 1);
    assert_eq!(joined[2].line, None);

    // As JSON, nested arguments, and a stream
    let json = mabat::load_generated::<Shipment>().by_key(1).json(&mut db.conn).await.unwrap();
    assert_eq!(json, [json!({ "id": 1, "carrier": "post", "line": { "product": "nut" } })]);
    let south = mabat::Nested::new().filter(mabat::filter::col("warehouse").eq("south"));
    let line = mabat::load_generated::<OrderLine>().by_key((1, 1)).nested("allocations", south);
    assert_eq!(line.one(&mut db.conn).await.unwrap().allocations, [Allocation { warehouse: "south".into() }]);
    let first = mabat::Nested::new().limit(1);
    let orders = mabat::load_generated::<Order>().order_by("id").nested("lines", first).all(&mut db.conn).await;
    assert_eq!(orders.unwrap().iter().map(|o| o.lines.len()).collect::<Vec<_>>(), [1, 1]);
    {
        use futures_util::TryStreamExt;
        let stream = mabat::load_generated::<OrderLine>().order_by("product").batch_size(2).stream(&mut db.conn);
        let lines: Vec<OrderLine> = stream.try_collect().await.unwrap();
        assert_eq!(lines.iter().map(|l| l.product.as_str()).collect::<Vec<_>>(), ["bolt", "gear", "nut"]);
        assert_eq!(lines[0].allocations.len(), 2);
    }

    // The checks of a registry pass, and its loads run
    let builder = Mabat::builder().register::<Order>().register::<Shipment>().register::<ShipmentJoined>();
    let mabat = builder.build(&mut db.conn).await.unwrap();
    assert!(mabat.report().is_ok(), "{}", mabat.report());
    let order = mabat.load::<Order>().by_key(2).one(&mut db.conn).await.unwrap();
    assert_eq!(order.lines[0].product, "gear");

    db.drop().await;
}

// Saving

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct EditLine {
    order_id: i64,
    line_no: i32,
    product: String,
    quantity: i32,
    #[view(child(fk = "order_id, line_no", order_by = "seq"))]
    allocations: Vec<EditAllocation>,
    #[view(child(through = "line_tag", fk = "order_id, line_no", target = "tag_id", order_by = "id"))]
    tags: Vec<TagRow>,
}

/// An element whose key holds the key of its parent: the fields keep the parent's values.
#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "allocation", key = "order_id, line_no, seq")]
struct EditAllocation {
    order_id: i64,
    line_no: i32,
    seq: i32,
    warehouse: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "tag")]
struct TagRow {
    id: i64,
    name: String,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "order_line", key = "order_id, line_no")]
struct LineKey {
    order_id: i64,
    line_no: i32,
}

#[derive(View, Debug, PartialEq, Clone)]
#[view(table = "shipment")]
struct EditShipment {
    id: i64,
    carrier: String,
    #[view(to_one(fk = "order_id, line_no"))]
    line: Option<LineKey>,
}

fn allocation(order_id: i64, line_no: i32, seq: i32, warehouse: &str) -> EditAllocation {
    EditAllocation { order_id, line_no, seq, warehouse: warehouse.into() }
}

#[tokio::test]
async fn saves_views_with_composite_keys() {
    let Some(mut db) = setup("composite_save").await else { return };
    let load = |order_id: i64, line_no: i32| mabat::load_generated::<EditLine>().by_key((order_id, line_no));

    // A whole save: the row is updated, its allocations made equal to the value's, its tags replaced
    let mut line = load(1, 1).one(&mut db.conn).await.unwrap();
    assert_eq!(line.allocations.len(), 2);
    line.quantity = 11;
    line.allocations.remove(0);
    line.allocations.push(allocation(1, 1, 3, "west"));
    line.tags.retain(|tag| tag.name == "heavy");
    mabat::save(&mut line, &mut db.conn).await.unwrap();
    let saved = load(1, 1).one(&mut db.conn).await.unwrap();
    assert_eq!(saved, line);
    assert_eq!(saved.allocations, [allocation(1, 1, 2, "south"), allocation(1, 1, 3, "west")]);
    assert_eq!(names_of(&saved.tags), ["heavy"]);
    // The other lines are as they were
    let other = load(2, 1).one(&mut db.conn).await.unwrap();
    assert_eq!((other.quantity, other.allocations.len(), other.tags.len()), (3, 1, 1));

    // Only what changed
    let before = saved.clone();
    let mut after = saved;
    after.product = "bolt M8".into();
    after.allocations[0].warehouse = "depot".into();
    after.allocations.pop();
    mabat::save_changes(&before, &mut after, &mut db.conn).await.unwrap();
    let saved = load(1, 1).one(&mut db.conn).await.unwrap();
    assert_eq!((saved.product.as_str(), saved.quantity), ("bolt M8", 11));
    assert_eq!(saved.allocations, [allocation(1, 1, 2, "depot")]);

    // A new line, with what it owns
    let mut new = EditLine {
        order_id: 2,
        line_no: 2,
        product: "cog".into(),
        quantity: 7,
        allocations: vec![allocation(2, 2, 1, "north")],
        tags: vec![TagRow { id: 1, name: "fragile".into() }],
    };
    mabat::save(&mut new, &mut db.conn).await.unwrap();
    assert_eq!(load(2, 2).one(&mut db.conn).await.unwrap(), new);

    // Many values at once
    let lines = mabat::load_generated::<EditLine>().by_keys([(1, 2), (2, 2)]).order_by("product").all(&mut db.conn);
    let mut lines = lines.await.unwrap();
    lines[0].quantity = 70;
    lines[1].allocations.push(allocation(1, 2, 1, "south"));
    mabat::save_all(&mut lines, &mut db.conn).await.unwrap();
    assert_eq!(load(2, 2).one(&mut db.conn).await.unwrap().quantity, 70);
    assert_eq!(load(1, 2).one(&mut db.conn).await.unwrap().allocations, [allocation(1, 2, 1, "south")]);

    // A reference by two columns writes both, or NULLs
    let mut shipment = mabat::load_generated::<EditShipment>().by_key(3).one(&mut db.conn).await.unwrap();
    assert_eq!(shipment.line, None);
    shipment.line = Some(LineKey { order_id: 2, line_no: 2 });
    mabat::save(&mut shipment, &mut db.conn).await.unwrap();
    let saved = mabat::load_generated::<EditShipment>().by_key(3).one(&mut db.conn).await.unwrap();
    assert_eq!(saved.line, Some(LineKey { order_id: 2, line_no: 2 }));
    let before = saved.clone();
    let mut after = saved;
    after.line = None;
    mabat::save_changes(&before, &mut after, &mut db.conn).await.unwrap();
    assert_eq!(mabat::load_generated::<EditShipment>().by_key(3).one(&mut db.conn).await.unwrap().line, None);

    // Deleting a line deletes what it owns
    assert!(mabat::delete::<EditLine, _>((2, 2), &mut db.conn).await.unwrap());
    assert!(!mabat::delete::<EditLine, _>((2, 2), &mut db.conn).await.unwrap());
    assert_eq!(load(2, 2).optional(&mut db.conn).await.unwrap(), None);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM allocation WHERE order_id = 2 AND line_no = 2")
        .fetch_one(&mut db.conn)
        .await
        .unwrap();
    assert_eq!(left, 0);

    db.drop().await;
}

fn names_of(tags: &[TagRow]) -> Vec<&str> {
    tags.iter().map(|tag| tag.name.as_str()).collect()
}
