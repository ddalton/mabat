use mabat::View;

#[derive(View)]
#[view(table = "order_line", key = "order_id, line_no")]
struct OrderLine {
    #[view(key)]
    order_id: i64,
    line_no: i32,
}

fn main() {}
