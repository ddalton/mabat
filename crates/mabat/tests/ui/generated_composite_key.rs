use mabat::View;

#[derive(View)]
#[view(table = "order_line", key = "order_id, line_no")]
struct OrderLine {
    order_id: i64,
    #[view(generated)]
    line_no: Option<i32>,
}

fn main() {}
