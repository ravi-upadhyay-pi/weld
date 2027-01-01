module Main (main) where

import Greeting (greet)

main :: IO ()
main = putStrLn (greet "weld" 21)
