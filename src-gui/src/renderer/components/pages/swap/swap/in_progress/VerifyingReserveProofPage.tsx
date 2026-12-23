import { useEffect, useState } from "react";
import { Box, Typography } from "@mui/material";
import {
  ReserveProofProblem,
  ReserveProofVerificationStatus,
} from "models/tauriModel";
import { TauriSwapProgressEventContent } from "models/tauriModelExt";
import { exhaustiveGuard } from "utils/typescriptUtils";
import CircularProgressWithSubtitle from "../components/CircularProgressWithSubtitle";

export function VerifyingReserveProofPage({
  status,
}: TauriSwapProgressEventContent<"VerifyingReserveProof">) {
  return (
    <CircularProgressWithSubtitle
      description={
        <>
          Checking that the maker has enough Monero
          <Typography
            variant="body2"
            component="span"
            color="text.secondary"
            sx={{ display: "block", minHeight: "3em", paddingTop: 0.5 }}
          >
            <StatusDetails status={status} />
          </Typography>
        </>
      }
    />
  );
}

export function ReserveProofVerificationFailedPage({
  problem,
}: TauriSwapProgressEventContent<"ReserveProofVerificationFailed">) {
  return (
    <Box
      sx={{ display: "flex", flexDirection: "column", gap: 1, padding: 2 }}
    >
      <Typography variant="h6">The swap did not start</Typography>
      <Typography variant="body2">{describeProblem(problem)}</Typography>
      <Typography variant="body2" color="text.secondary">
        Close this swap and choose another offer or try again later.
      </Typography>
    </Box>
  );
}

function StatusDetails({ status }: { status: ReserveProofVerificationStatus }) {
  switch (status.type) {
    case "Verifying":
      return "Verifying the reserve proof with the Monero node";
    case "RequestingNewQuote":
      return `${describeProblem(status.content.problem)} Requesting a new proof (${status.content.attempt} of ${status.content.max_attempts})`;
    case "WaitingForRetry":
      return (
        <>
          {describeProblem(status.content.problem)}{" "}
          <RetryCountdown retryAtTs={status.content.retry_at_ts} />
        </>
      );
    default:
      return exhaustiveGuard(status);
  }
}

function RetryCountdown({ retryAtTs }: { retryAtTs: number }) {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 250);
    return () => clearInterval(id);
  }, []);

  const secondsLeft = Math.max(Math.ceil(retryAtTs - now / 1000), 0);

  return `Retrying in ${secondsLeft} ${secondsLeft === 1 ? "second" : "seconds"}`;
}

function describeProblem(problem: ReserveProofProblem): string {
  switch (problem) {
    case ReserveProofProblem.MoneroNodeUnreachable:
      return "The Monero node did not answer correctly.";
    case ReserveProofProblem.MakerUnreachable:
      return "The maker did not answer.";
    case ReserveProofProblem.ProofMissing:
      return "The maker did not send a reserve proof.";
    case ReserveProofProblem.ProofInvalid:
      return "The reserve proof of the maker is not valid.";
    case ReserveProofProblem.ReserveTooSmall:
      return "The maker did not prove enough Monero for this swap.";
    default:
      return exhaustiveGuard(problem);
  }
}
