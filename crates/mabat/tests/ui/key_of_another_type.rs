use mabat::View;

#[derive(View)]
#[view(table = "task")]
struct TaskView {
    id: i64,
    name: String,
}

fn main() {
    // The key of a task is an `i64`
    let _ = mabat::load_generated::<TaskView>().by_key("seven");
}
