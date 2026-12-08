#!/bin/sh
# Builds tools/probe-office-service-macos/probe-office-service-macos using swiftc.
set -eu
cd "$(dirname "$0")"
swiftc -O -framework Foundation main.swift -o probe-office-service-macos
echo "Built: $(pwd)/probe-office-service-macos"
