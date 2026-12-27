import { QueryClientProvider, useQueryClient } from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { StrictMode, useEffect, useMemo, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { LoadingState } from "./components/ui/spinner";
import { ToastViewport } from "./components/ui/toast-viewport";
import { createDashboardQueryClient } from "./lib/management-client";
import {
  AuthProvider,
  registerUnauthorizedHandler,
  useAuth,
} from "./lib/operator-auth";
import { ThemeSync } from "./lib/theme-store";
import { router } from "./router";
import "./app.css";

function redirectToLogin() {
  window.location.replace(`${import.meta.env.BASE_URL}login`);
}

function AuthenticatedQueryProvider({ children }: { children: ReactNode }) {
  const { clearAuth } = useAuth();
  const queryClient = useMemo(() => createDashboardQueryClient(), []);

  useEffect(
    () =>
      registerUnauthorizedHandler(() => {
        clearAuth();
        queryClient.clear();
        redirectToLogin();
      }),
    [clearAuth, queryClient],
  );

  return (
    <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
  );
}

function DashboardRouter() {
  const auth = useAuth();
  const queryClient = useQueryClient();

  if (!auth.ready) {
    return (
      <div className="mx-auto flex min-h-dvh max-w-md items-center justify-center p-6">
        <div className="w-full">
          <LoadingState rows={2} />
        </div>
      </div>
    );
  }

  return <RouterProvider router={router} context={{ queryClient, auth }} />;
}

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ThemeSync />
    <AuthProvider>
      <AuthenticatedQueryProvider>
        <DashboardRouter />
        <ToastViewport />
      </AuthenticatedQueryProvider>
    </AuthProvider>
  </StrictMode>,
);
