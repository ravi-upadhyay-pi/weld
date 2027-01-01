#include "math.h"

#ifndef MATH_SCALE
#define MATH_SCALE 1
#endif

int math_scaled_add(int a, int b) {
    return (a + b) * MATH_SCALE;
}
