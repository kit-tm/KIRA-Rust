#!/bin/sh
until [ -f /kirad/start ]
do
     sleep 5
done

# KeLLy topology discovery, waits for the control socket of kirad
./kellyd &
./kirad
