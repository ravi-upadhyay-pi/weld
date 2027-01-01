#include "greeter.h"
#include "math.h"
#include <cassert>

int main() {
    assert(math_scaled_add(2, 3) == 10);
    assert(greet_value(3, 4) == 14);
    return 0;
}
