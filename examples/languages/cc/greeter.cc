#include "greeter.h"
#include "math.h"
#include <string>

extern "C" int greet_value(int a, int b) {
    std::string rendered = std::to_string(math_scaled_add(a, b));
    return std::stoi(rendered);
}
