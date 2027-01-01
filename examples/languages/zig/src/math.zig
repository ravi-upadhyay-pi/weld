const helper = @import("helper.zig");

pub fn addAndScale(a: i64, b: i64, factor: i64) i64 {
    return helper.scale(a + b, factor);
}
