#!/usr/bin/env bash
# 35bd:0101 is the Bigscreen Beyond
for _ in $(seq 1 60); do
    grep -qs '^35bd$' /sys/bus/usb/devices/*/idVendor && grep -qs '^0101$' /sys/bus/usb/devices/*/idProduct && exit 0
    sleep 1
done
echo "Bigscreen Beyond not found on USB, starting Monado anyway"
