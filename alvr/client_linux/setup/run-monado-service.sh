#!/usr/bin/env bash
# Monado keeps running without video when the GPU reports a lost device, which happens when Monado
# and KWin set up the displays at the same time
fifo="$XDG_RUNTIME_DIR/alvr-monado-log.fifo"
rm -f "$fifo" && mkfifo "$fifo"
ready="$XDG_RUNTIME_DIR/alvr-monado-ready"
rm -f "$ready"
# monado-service quits when stdin closes
"${MONADO_BIN:-/usr/bin/monado-service}" < <(exec sleep infinity) >"$fifo" 2>&1 &
pid=$!
trap 'kill -TERM $pid 2>/dev/null; wait $pid; exit 0' TERM INT
while IFS= read -r line; do
    printf '%s\n' "$line"
    case "$line" in
        *"Started vblank event thread!"*)
            touch "$ready" ;;
        *VK_ERROR_DEVICE_LOST*|*"ERROR [vblank_event_func]"*)
            echo "alvr-monado: display lost, restarting Monado"
            kill -TERM $pid
            for _ in $(seq 1 50); do kill -0 $pid 2>/dev/null || break; sleep 0.1; done
            kill -KILL $pid 2>/dev/null
            exit 1 ;;
        *"Cannot add device after setup"*)
            # A controller or tracker turned on after Monado's discovery window: Monado can't add
            # it later, so restart to pick it up
            echo "alvr-monado: new tracked device, restarting Monado to add it"
            kill -TERM $pid
            for _ in $(seq 1 50); do kill -0 $pid 2>/dev/null || break; sleep 0.1; done
            kill -KILL $pid 2>/dev/null
            exit 1 ;;
    esac
done < "$fifo"
wait $pid
