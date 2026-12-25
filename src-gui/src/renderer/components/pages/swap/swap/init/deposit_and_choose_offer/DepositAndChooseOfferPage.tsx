import {
  Typography,
  Box,
  CircularProgress,
  Paper,
  Divider,
  Pagination,
  Menu,
  MenuItem,
  ListItemIcon,
  ListItemText,
  Tooltip,
} from "@mui/material";
import SortIcon from "@mui/icons-material/Sort";
import CheckIcon from "@mui/icons-material/Check";
import RefreshIcon from "@mui/icons-material/Refresh";
import PromiseInvokeButton from "renderer/components/PromiseInvokeButton";
import { syncBitcoinBalance } from "renderer/rpc";
import ActionableMonospaceTextBox from "renderer/components/other/ActionableMonospaceTextBox";
import MakerOfferItem from "./MakerOfferItem";
import MakerDiscoveryStatus from "./MakerDiscoveryStatus";
import {
  isContextWithBitcoinWallet,
  TauriSwapProgressEventContent,
} from "models/tauriModelExt";
import { SatsAmount } from "renderer/components/other/Units";
import OnChainStorageFeeLabel from "renderer/components/other/OnChainStorageFeeLabel";
import { useEffect, useState } from "react";
import { OfferSortMode } from "utils/sortUtils";
import { useCachedMakerOffers } from "./useCachedMakerOffers";
import { useSettings } from "store/hooks";

const SORT_OPTIONS: { value: OfferSortMode; label: string }[] = [
  { value: "large", label: "Large swaps" },
  { value: "small", label: "Small swaps" },
  { value: "cheapest", label: "Cheapest" },
];

export default function DepositAndChooseOfferPage({
  deposit_address,
  balance,
  max_giveable,
  min_bitcoin_lock_tx_fee,
  apollo_fee,
  known_quotes,
}: TauriSwapProgressEventContent<"WaitingForBtcDeposit">) {
  const [currentPage, setCurrentPage] = useState(1);
  const [sortMode, setSortMode] = useState<OfferSortMode>("cheapest");
  const [sortAnchorEl, setSortAnchorEl] = useState<null | HTMLElement>(null);
  const offersPerPage = 3;
  const isApolloEnabled = useSettings((s) => s.enableApolloV2);
  const isApolloFeePending = isApolloEnabled && max_giveable == null;

  const makerOffers = useCachedMakerOffers(
    known_quotes,
    sortMode,
    offersPerPage,
  );

  const currentSortLabel =
    SORT_OPTIONS.find((o) => o.value === sortMode)?.label ?? "";

  // Pagination calculations
  const totalPages = Math.max(1, Math.ceil(makerOffers.length / offersPerPage));

  const clampedPage = Math.min(currentPage, totalPages);
  const startIndex = (clampedPage - 1) * offersPerPage;
  const endIndex = startIndex + offersPerPage;
  const paginatedOffers = makerOffers.slice(startIndex, endIndex);

  const handlePageChange = (
    event: React.ChangeEvent<unknown>,
    value: number,
  ) => {
    setCurrentPage(Math.min(value, totalPages));
  };

  return (
    <Box
      sx={{
        display: "flex",
        flexDirection: "column",
        gap: 3,
      }}
    >
      <Box
        sx={{
          display: "flex",
          flexDirection: { xs: "column", md: "row" },
          gap: 2,
        }}
      >
        <Box sx={{ flexGrow: 1, flexShrink: 0, minWidth: "12em" }}>
          <Typography variant="body1">Bitcoin Balance</Typography>
          <Box sx={{ display: "flex", alignItems: "center", gap: 0.5 }}>
            <Typography variant="h5">
              <SatsAmountOrSpinner amount={balance} />
            </Typography>
            <PromiseInvokeButton
              isIconButton
              onInvoke={syncBitcoinBalance}
              displayErrorSnackbar
              contextRequirement={isContextWithBitcoinWallet}
              tooltipTitle="Refresh balance"
              aria-label="Refresh balance"
            >
              <RefreshIcon />
            </PromiseInvokeButton>
          </Box>
          <Box sx={{ mt: 0.5 }}>
            <Typography variant="body2" color="text.secondary">
              Network fee:{" "}
              <SatsAmountOrSpinner amount={min_bitcoin_lock_tx_fee} />
            </Typography>
            {(apollo_fee != null || isApolloFeePending) && (
              <Typography variant="body2" color="text.secondary">
                <OnChainStorageFeeLabel />: <SatsAmountOrSpinner amount={apollo_fee} />
              </Typography>
            )}
            <Typography variant="body2">
              Available to swap: <SatsAmountOrSpinner amount={max_giveable} />
            </Typography>
          </Box>
        </Box>

        <Divider
          orientation="vertical"
          flexItem
          sx={{
            marginX: { xs: 0, md: 1 },
            marginY: { xs: 1, md: 0 },
            display: { xs: "none", md: "block" },
          }}
        />
        <Divider
          orientation="horizontal"
          flexItem
          sx={{
            marginX: { xs: 0, md: 1 },
            marginY: { xs: 1, md: 0 },
            display: { xs: "block", md: "none" },
          }}
        />

        <Box
          sx={{
            flexShrink: 1,
            display: "flex",
            flexDirection: "column",
            gap: 1,
          }}
        >
          <Typography variant="body1">Deposit</Typography>
          <Typography variant="body2" color="text.secondary">
            Send Bitcoin to your internal wallet to swap it for the amount of Monero you want
          </Typography>
          <ActionableMonospaceTextBox content={deposit_address} />
        </Box>
      </Box>

      {/* Available Makers Section */}
      <Box>
        {/* Maker Discovery Status */}
        <MakerDiscoveryStatus />

        {/* Real Maker Offers */}
        <Box>
          {makerOffers.length > 0 && (
            <>
              <Box
                sx={{
                  display: "flex",
                  justifyContent: "flex-end",
                  alignItems: "center",
                  mb: 0.5,
                }}
              >
                <Tooltip title={`Sort: ${currentSortLabel}`}>
                  <Box
                    component="button"
                    type="button"
                    onClick={(e) =>
                      setSortAnchorEl(e.currentTarget as HTMLElement)
                    }
                    sx={{
                      display: "flex",
                      alignItems: "center",
                      gap: 0.5,
                      px: 0.75,
                      py: 0.25,
                      border: "none",
                      background: "transparent",
                      color: "inherit",
                      cursor: "pointer",
                      borderRadius: 1,
                      opacity: 0.6,
                      "&:hover": {
                        opacity: 1,
                        bgcolor: "action.hover",
                      },
                    }}
                  >
                    <Typography variant="caption" color="text.secondary">
                      Sorting
                    </Typography>
                    <SortIcon fontSize="small" />
                  </Box>
                </Tooltip>
                <Menu
                  anchorEl={sortAnchorEl}
                  open={Boolean(sortAnchorEl)}
                  onClose={() => setSortAnchorEl(null)}
                  anchorOrigin={{ vertical: "bottom", horizontal: "right" }}
                  transformOrigin={{ vertical: "top", horizontal: "right" }}
                >
                  {SORT_OPTIONS.map((option) => (
                    <MenuItem
                      key={option.value}
                      selected={option.value === sortMode}
                      onClick={() => {
                        setSortMode(option.value);
                        setCurrentPage(1);
                        setSortAnchorEl(null);
                      }}
                      dense
                    >
                      <ListItemIcon sx={{ minWidth: 28 }}>
                        {option.value === sortMode && (
                          <CheckIcon fontSize="small" />
                        )}
                      </ListItemIcon>
                      <ListItemText>{option.label}</ListItemText>
                    </MenuItem>
                  ))}
                </Menu>
              </Box>
              <Box sx={{ display: "flex", flexDirection: "column", gap: 1 }}>
                {paginatedOffers.map((quote) => {
                  const peerId = quote.quote_with_address.peer_id;
                  return (
                    <MakerOfferItem
                      key={quote.isDuplicate ? `${peerId}-dup` : peerId}
                      quoteWithAddress={quote.quote_with_address}
                      requestId={quote.approval?.request_id}
                      maxGiveable={max_giveable}
                      showAsPriority={!quote.isDuplicate}
                    />
                  );
                })}
              </Box>

              {totalPages > 1 && (
                <Box sx={{ display: "flex", justifyContent: "center", mt: 2 }}>
                  <Pagination
                    count={totalPages}
                    page={clampedPage}
                    onChange={handlePageChange}
                    color="primary"
                  />
                </Box>
              )}
            </>
          )}

          {/* TODO: Differentiate between no makers found and still loading */}
          {makerOffers.length === 0 && (
            <Paper variant="outlined" sx={{ p: 3, textAlign: "center" }}>
              <Typography variant="body1" color="textSecondary">
                Searching for available makers...
              </Typography>
              <Typography variant="body2" color="textSecondary" sx={{ mt: 1 }}>
                Please wait while we find the best offers for your swap.
              </Typography>
            </Paper>
          )}
        </Box>
      </Box>
    </Box>
  );
}

function SatsAmountOrSpinner({ amount }: { amount: number | null | undefined }) {
  if (amount == null) {
    return <CircularProgress size="0.8em" color="inherit" />;
  }

  return <SatsAmount amount={amount} />;
}
