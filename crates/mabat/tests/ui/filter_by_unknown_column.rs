use mabat::View;

#[derive(View)]
#[view(table = "task")]
struct TaskView {
    id: i64,
    name: String,
}

fn main() {
    // `status` is neither a field nor a filterable column
    let _ = mabat::load_generated::<TaskView>().filter_by(|task| task.status.eq("open"));
}
