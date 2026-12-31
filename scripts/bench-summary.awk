BEGIN{OFS=",";CONVFMT="%2.2f"}
function inmibpers(n)
{
    n /= (1024 * 1024)
    return n " MiB/s"
}
{print $1,$2,$3,$4,$5,inmibpers($6),$7+"",inmibpers($8),$9+""}
