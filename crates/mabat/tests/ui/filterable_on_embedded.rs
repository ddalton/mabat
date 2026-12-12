use mabat::View;

#[derive(View)]
#[view(embedded, filterable = "city")]
struct Address {
    street: String,
}

fn main() {}
