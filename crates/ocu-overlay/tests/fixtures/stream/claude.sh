#!/bin/sh
# Stands in for claude in tests: the script to run arrives as the system prompt.
args="$*"
while [ "$1" != "--system-prompt" ]; do shift; done
eval "$2"
