# "USED WRITTEN WHY" of the SATA drive /dev/$1 as smartctl tells root: the standard ATA "device statistics" first, a maker's
# attributes only where a drive keeps none. Plain sh; drive_wear.sh holds it for a login that is root, and the hourly root
# timer (drive_wear_timer.sh) holds the same.
_drive_smart() {
  _t=; ! command -v timeout >/dev/null 2>&1 || _t='timeout 20'
  $_t smartctl -A -l devstat "/dev/$1" 2>/dev/null | awk '
    function num(s) { return s ~ /^[0-9]+$/ }
    /Percentage Used Endurance Indicator/ && num($4) { std = $4 }
    /Logical Sectors Written/ && num($4) { sectors = $4 }
    $2 == "Wear_Leveling_Count" { count = 100 - $4; raw = $10 }
    $2 ~ /^(Media_Wearout_Indicator|SSD_Life_Left|Percent_Lifetime_Remain)$/ { left = 100 - $4 }
    $1 == 241 && num($10) { lba = $10; name = $2 }
    END {
      w = 0
      if (sectors != "") {
        # Some drives wrap this counter at 2^41 bytes: attribute 241 stands for it where exactly one unit of it agrees.
        w = sectors * 512; m = 2 ^ 41
        if (w < m && lba > 0) {
          split("512 1048576 33554432 1073741824 1000000000", unit, " ")
          for (i = 1; i <= 5; i++) {
            all = lba * unit[i]; tol = unit[i] + 268435456; d = all - w; d -= int(d / m) * m
            if (d < 0) d += m
            if (d > m - d) d = m - d
            if (all >= w - tol && d <= tol) { hits++; found = all }
          }
          if (hits == 1) w = found
        }
      } else if (name == "Total_LBAs_Written") w = lba * 512
      # A wear count that still stands at 0 after a TB written is a counter its maker never moves.
      if (std == "" && count != "" && raw == 0 && w >= 1e12) { print "- - counter"; exit }
      u = std != "" ? std : count != "" ? count : left
      if (u == "") print "- - silent"
      else printf "%d %s -\n", u, (w > 0 ? sprintf("%.0f", w) : "-")
    }'
}
