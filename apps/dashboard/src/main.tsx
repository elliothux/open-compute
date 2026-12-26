import {
  QueryCache,
  QueryClient,
  QueryClientProvider,
  useQueryClient,
} from "@tanstack/react-query";
import { RouterProvider } from "@tanstack/react-router";
import { StrictMode, useMemo, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { APIError } from "@open-compute/sdk";
import { LoadingState } from "./components/ui/spinner";
import { ToastViewport } from "./components/ui/toast-viewport";
import { AuthProvider, useAuth } from "./lib/operator-auth";
import { ThemeSync } from "./lib/theme-store";
import { router } from "./router";
import "./app.css";

function redirectToLogin() {
  window.location.replace(`${import.meta.env.BASE_URL}login`);
}

function AuthenticatedQueryProvider({ children }: { children: ReactNode }) {
  const { clearAuth } = useAuth();
  const queryClient = useMemo(() => {
    const client = new QueryClient({
      queryCache: new QueryCache({
        onError: (error) => {
          if (error instanceof APIError && error.status === 401) {
            clearAuth();
            client.clear();
            redirectToLogin();
          }
        },
      }),
      defaultOptions: {
        queries: {
          retry(failureCount, error) {
            if (error instanceof APIError) {
              if (error.status === 401 || error.status === 403) return false;
              if (error.status >= 400 && error.status < 500) return false;
            }
            return failureCount < 2;
          },
          staleTime: 15_000,
          refetchOnWindowFocus: false,
        },
        mutations: {
          retry: false,
          onError: (error) => {
            if (error instanceof APIError && error.status === 401) {
              clearAuth();
              client.clear();
              redirectToLogin();
            }
          },
        },
      },
    });
    return client;
  }, [clearAuth]);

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
