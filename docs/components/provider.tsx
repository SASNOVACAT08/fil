'use client';
import { RootProvider } from 'fumadocs-ui/provider/next';
import type { ComponentProps } from 'react';
import SearchDialog from '@/components/search';

// RootProvider with the static search dialog (a component can't be passed from a server layout).
export function Provider(props: Omit<ComponentProps<typeof RootProvider>, 'search'>) {
  return <RootProvider search={{ SearchDialog }} {...props} />;
}
