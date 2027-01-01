module Greeting (greet) where

import Math (double)

greet :: String -> Int -> String
greet name n = "hello " ++ name ++ " " ++ show (double n)
