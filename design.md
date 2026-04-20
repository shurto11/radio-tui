# radio-tui
## 実装
- rust
- viライク

> $ rx_fm -f 94700000 -M wbfm -c eu -s 200000 -r 44100 -g "LNA=40,VGA=40,AMP=0" -E dc -d "driver=hackrf" - | pacat --format=s16le --rate=44100 --channels=1 --device=bluez_sink.04_21_44_09_9B_7E.a2dp_sink
自動でこのコマンドの数値を適切なものに変えて実行できるように

## デザイン
1. デバイス
2. ラジオ局
を選択できるようにする

## デバイス
- このPCなら
 aplay -D plughw:0,0 -r 32000 -f S16_LE -t raw -c 1
- bluetoothなら
pacat --format=s16le --rate=44100 --channels=1 --device=bluez_sink.04_21_44_09_9B_7E.a2dp_sink

## ラジオ局
- FM Haro! 76.1MHz
- K-MIX 78.4MHz
- NHK-FM 82.1MHz
- SBSラジオ 94.7MHz
