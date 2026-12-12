use mabat::View;

#[derive(View)]
#[view(table = "category")]
struct Crumb {
    name: String,
    #[view(to_one(fk = "parent_id", join, depth = 2))]
    parent: Option<Box<Crumb>>,
}

fn main() {}
