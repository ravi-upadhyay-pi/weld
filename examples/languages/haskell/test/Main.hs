module Main (main) where

import Greeting (greet)
import System.Exit (exitFailure)

main :: IO ()
main = if greet "weld" 21 == "hello weld 42" then pure () else exitFailure
