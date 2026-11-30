import { Box, CssBaseline } from "@mui/material";
import {
  ThemeProvider,
  Theme,
  StyledEngineProvider,
} from "@mui/material/styles";
import { Route, MemoryRouter as Router, Routes } from "react-router-dom";
import Navigation, { drawerWidth } from "./navigation/Navigation";
import SettingsPage from "./pages/help/SettingsPage";
import HistoryPage from "./pages/history/HistoryPage";
import SwapPage from "./pages/swap/SwapPage";
import WalletPage from "./pages/wallet/WalletPage";
import GlobalSnackbarProvider from "./snackbar/GlobalSnackbarProvider";
import UpdaterDialog from "./modal/updater/UpdaterDialog";
import { useAppDispatch, useSettings } from "store/hooks";
import {
  setUiZoomPercent,
  UI_ZOOM_PERCENT_DEFAULT,
  UI_ZOOM_PERCENT_STEP,
} from "store/features/settingsSlice";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import logger from "utils/logger";
import { Theme as ThemeEnum, themes } from "./theme";
import { useEffect } from "react";
import { setupBackgroundTasks } from "renderer/background";
import "@fontsource/roboto";
import FeedbackPage from "./pages/feedback/FeedbackPage";
import IntroductionModal from "./modal/introduction/IntroductionModal";
import MoneroWalletPage from "./pages/monero/MoneroWalletPage";
import SeedSelectionDialog from "./modal/seed-selection/SeedSelectionDialog";
import { LocalizationProvider } from "@mui/x-date-pickers/LocalizationProvider";
import { AdapterDayjs } from "@mui/x-date-pickers/AdapterDayjs";
import PasswordEntryDialog from "./modal/password-entry/PasswordEntryDialog";
import ContextErrorDialog from "./modal/context-error/ContextErrorDialog";
import { GlobalDonationTipDialog } from "./modal/donation-tip/DonationTipDialog";
import ErrorBoundary from "./other/ErrorBoundary";

declare module "@mui/material/styles" {
  interface Theme {
    // Add your custom theme properties here if needed
  }
  interface ThemeOptions {
    // Add your custom theme options here if needed
  }
}

/// Applies the zoom setting to the webview and binds Ctrl/Cmd with +, - and 0 to it.
function useUiZoom() {
  const uiZoomPercent = useSettings((s) => s.uiZoomPercent);
  const dispatch = useAppDispatch();

  useEffect(() => {
    getCurrentWebview()
      .setZoom(uiZoomPercent / 100)
      .catch((error) => logger.error(error, "Failed to set the UI zoom"));
  }, [uiZoomPercent]);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (!event.ctrlKey && !event.metaKey) return;

      const targetPercent = {
        "+": uiZoomPercent + UI_ZOOM_PERCENT_STEP,
        "=": uiZoomPercent + UI_ZOOM_PERCENT_STEP,
        "-": uiZoomPercent - UI_ZOOM_PERCENT_STEP,
        "0": UI_ZOOM_PERCENT_DEFAULT,
      }[event.key];
      if (targetPercent === undefined) return;

      event.preventDefault();
      dispatch(setUiZoomPercent(targetPercent));
    }

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [uiZoomPercent, dispatch]);
}

export default function App() {
  useEffect(() => {
    setupBackgroundTasks();
  }, []);

  useUiZoom();

  const theme = useSettings((s) => s.theme);
  const currentTheme = themes[theme] || themes[ThemeEnum.Dark];

  console.log("Current theme:", { theme, currentTheme });

  return (
    <ErrorBoundary>
      <StyledEngineProvider injectFirst>
        <ThemeProvider theme={currentTheme}>
          <LocalizationProvider dateAdapter={AdapterDayjs}>
            <CssBaseline />
            <GlobalSnackbarProvider>
              <IntroductionModal />
              <GlobalDonationTipDialog />
              <SeedSelectionDialog />
              <PasswordEntryDialog />
              <ContextErrorDialog />
              <Router>
                <Navigation />
                <InnerContent />
                <UpdaterDialog />
              </Router>
            </GlobalSnackbarProvider>
          </LocalizationProvider>
        </ThemeProvider>
      </StyledEngineProvider>
    </ErrorBoundary>
  );
}

function InnerContent() {
  return (
    <Box
      sx={{
        padding: { xs: 2, sm: 4 },
        paddingTop: { xs: 7, sm: 4 },
        marginLeft: { xs: 0, sm: drawerWidth },
        maxHeight: `100vh`,
        flex: 1,
      }}
    >
      <Routes>
        <Route
          path="/"
          element={
            <ErrorBoundary>
              <MoneroWalletPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/monero-wallet"
          element={
            <ErrorBoundary>
              <MoneroWalletPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/swap"
          element={
            <ErrorBoundary>
              <SwapPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/history"
          element={
            <ErrorBoundary>
              <HistoryPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/bitcoin-wallet"
          element={
            <ErrorBoundary>
              <WalletPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/settings"
          element={
            <ErrorBoundary>
              <SettingsPage />
            </ErrorBoundary>
          }
        />
        <Route
          path="/feedback"
          element={
            <ErrorBoundary>
              <FeedbackPage />
            </ErrorBoundary>
          }
        />
      </Routes>
    </Box>
  );
}
